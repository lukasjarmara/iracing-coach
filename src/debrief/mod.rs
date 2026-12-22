//! Post-session debrief: `.ibt` and Garage 61 lap analysis with its own window.

mod charts;
pub mod garage61;
pub mod ibt;
pub mod overlay_lap;
pub mod ui;
pub mod watcher;

use std::path::PathBuf;

use garage61::{
    analyze_g61_csv_laps, fetch_g61_lap_csv, list_g61_laps, overlay_g61_reference_lap,
    parse_g61_csv_files,
};
use ibt::analyzer::analyze_ibt;
use ibt::parser::{parse_ibt_bytes, parse_ibt_file};
use ibt::sample::generate_sample_ibt_bytes;
use ibt::{format_delta, format_lap_time};

/// Prints a corner-by-corner debrief of `.ibt` files, Garage 61 CSVs or a Garage 61 lap.
pub fn print_cli_debrief(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--g61-list") {
        let token = std::env::var("GARAGE61_TOKEN").unwrap_or_default();
        let mut laps = list_g61_laps(&token)?;
        laps.truncate(15);
        println!("Garage 61 — recent telemetry laps ({}):", laps.len());
        for l in laps {
            println!(
                "{}  {:>9}  {}  {} ({}) — {}",
                l.id,
                format_lap_time(Some(l.lap_time_sec)),
                if l.clean { "CLEAN" } else { "OFF  " },
                l.track_name,
                l.track_variant,
                l.car_name
            );
        }
        return Ok(());
    }

    let g61_lap = args
        .windows(2)
        .find(|w| w[0] == "--g61-lap")
        .map(|w| w[1].clone());
    let g61_ref = args
        .windows(2)
        .find(|w| w[0] == "--g61-ref")
        .map(|w| w[1].clone());

    let mut files: Vec<PathBuf> = Vec::new();
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--g61-lap" || a == "--g61-ref" {
            skip_next = true;
            continue;
        }
        if !a.starts_with("--") {
            files.push(PathBuf::from(a));
        }
    }

    let (mut d, label) = if let Some(lap_id_or_url) = g61_lap {
        let token = std::env::var("GARAGE61_TOKEN").unwrap_or_default();
        let (lap_id, csv) = fetch_g61_lap_csv(&lap_id_or_url, &token)?;
        let analysis = analyze_g61_csv_laps(&[(lap_id.clone(), csv)], 5000.0)?;
        (analysis, format!("g61:{}", lap_id))
    } else if !files.is_empty()
        && files.iter().all(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("csv"))
                .unwrap_or(false)
        })
    {
        let refs: Vec<&std::path::Path> = files.iter().map(|p| p.as_path()).collect();
        let (analysis, _bytes) = parse_g61_csv_files(&refs)?;
        (analysis, format!("{} Garage 61 CSV(s)", files.len()))
    } else if let Some(first) = files.first() {
        let (parsed, _len) = parse_ibt_file(first)?;
        let mut sessions = ibt::analyzer::analyze_sessions(&parsed);
        if sessions.len() > 1 {
            let list: Vec<String> = sessions
                .iter()
                .map(|a| format!("{} ({} clean)", a.meta.session_type, a.clean_lap_count))
                .collect();
            println!("Sessions in file: {}", list.join(", "));
        }
        let idx = sessions
            .iter()
            .rposition(|a| a.clean_lap_count > 0)
            .unwrap_or(sessions.len() - 1);
        let d = sessions.swap_remove(idx);
        let label = format!("{} · {}", first.display(), d.meta.session_type);
        (d, label)
    } else {
        let bytes = generate_sample_ibt_bytes(30);
        let parsed = parse_ibt_bytes(&bytes)?;
        (
            analyze_ibt(&parsed),
            "spa_gt3_practice_sample.ibt".to_string(),
        )
    };

    if let Some(ref_path) = g61_ref {
        let csv = std::fs::read_to_string(&ref_path)
            .map_err(|e| format!("Failed reading Garage 61 ref {}: {}", ref_path, e))?;
        overlay_g61_reference_lap(&mut d, &csv)?;
    }
    println!(
        "Debrief — {} | {} ({})",
        d.meta.track_name, d.meta.car_name, label
    );
    println!(
        "Clean laps: {} (excluded: {}) | Best: {} | Theoretical best: {} | Gain: {} | Drift: {}/lap",
        d.clean_lap_count,
        d.excluded_lap_count,
        format_lap_time(d.best_clean_lap_sec),
        format_lap_time(d.theoretical_best_sec),
        d.potential_gain_sec
            .map(|g| format!("-{:.3}s", g))
            .unwrap_or_else(|| "—".to_string()),
        format_delta(d.pace_drift_sec_per_lap, 2),
    );
    println!();
    println!(
        "{:<6} {:<13} {:>9} {:>9} {:>12} {:>10} {:>10}",
        "Corner", "Distance", "Median loss", "Max loss", "Recurrence", "Brake ±m", "Apex ±km/h"
    );
    let mut segs = d.segments.clone();
    segs.sort_by(|a, b| b.median_loss_sec.total_cmp(&a.median_loss_sec));
    for s in segs {
        println!(
            "{:<6} {:>4.0}–{:<6.0}m {:>9} {:>9} {:>4}/{:<2} ({:>3.0}%) {:>10} {:>10.1}",
            s.label,
            s.start_meters,
            s.end_meters,
            format_delta(Some(s.median_loss_sec), 3),
            format_delta(Some(s.max_loss_sec), 3),
            s.recurrence_count,
            s.clean_lap_count,
            s.recurrence_rate * 100.0,
            s.brake_point_spread_meters
                .map(|v| format!("±{:.1}", v))
                .unwrap_or_else(|| "—".to_string()),
            s.apex_speed_spread_kph,
        );
    }
    let lockups = d.lockups.as_deref().unwrap_or(&[]);
    if !lockups.is_empty() {
        println!();
    }
    for l in lockups {
        println!("{}", ui::lockup_text(l, &d.segments));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debrief::ibt::analyzer::compute_segments_and_envelope;
    use crate::debrief::ibt::types::G61_LAP;

    #[test]
    fn a_debrief_lap_becomes_the_overlay_reference_for_its_combo() {
        let parsed = parse_ibt_bytes(&generate_sample_ibt_bytes(20)).unwrap();
        let combo = parsed.meta.combo.expect("sample has CarID and TrackID");
        assert_eq!(combo, (169, 163));
        let d = analyze_ibt(&parsed);
        let n = d.default_ref_lap.unwrap();
        let lap = &d.resampled_laps[&n];
        let lap_time = d
            .laps
            .iter()
            .find(|l| l.lap_number == n)
            .unwrap()
            .lap_time_sec;

        let dir = tempfile::tempdir().unwrap();
        overlay_lap::choose(dir.path(), combo, lap, "Lap 3").unwrap();
        assert_eq!(
            overlay_lap::chosen_label(dir.path(), combo).as_deref(),
            Some("Lap 3")
        );
        assert!(
            overlay_lap::chosen_label(dir.path(), (169, 1)).is_none(),
            "other track"
        );

        let path = crate::engine::chosen_reference_path(dir.path(), combo.0, combo.1);
        let from_file = |track| {
            overlay_lap::choose_csv(
                &dir.path().join("to"),
                combo,
                Some(track),
                60.0,
                &path,
                "Lap 3",
            )
        };
        assert!(from_file(7000.0).is_ok());
        assert!(from_file(3000.0).is_err(), "a lap of another track");
        let r =
            crate::engine::Reference::load(&path, Some(7000.0), &Default::default(), None).unwrap();
        assert!(
            (r.lookup.lap_time_s - lap_time).abs() < 0.1,
            "{} vs {lap_time}",
            r.lookup.lap_time_s
        );
        assert!(!r.cues.is_empty());

        // A recording made with it opens against it.
        let recording = dir.path().join("stint.ibt");
        let opened = |after_pick: i64| {
            let picked = std::fs::metadata(path.with_extension("txt")).unwrap();
            let at = picked.modified().unwrap();
            let step = std::time::Duration::from_secs(after_pick.unsigned_abs());
            let at = if after_pick < 0 { at - step } else { at + step };
            let file = std::fs::File::create(&recording).unwrap();
            file.set_modified(at).unwrap();
            let mut sessions = vec![d.clone()];
            overlay_lap::compare_with_picked(dir.path(), &recording, &mut sessions);
            sessions.remove(0)
        };
        let s = opened(60);
        assert_eq!(
            (s.default_ref_lap, s.default_comp_lap),
            (Some(G61_LAP), Some(n))
        );
        assert_eq!(s.picked_label.as_deref(), Some("Lap 3"));
        let s = opened(-60);
        assert_eq!(s.default_ref_lap, Some(n), "picked after the recording");

        overlay_lap::clear(dir.path(), combo).unwrap();
        assert!(overlay_lap::chosen_label(dir.path(), combo).is_none());
    }

    #[test]
    fn round_trip_binary_ibt_and_yaml_meta() {
        let bytes = generate_sample_ibt_bytes(20);
        let parsed = parse_ibt_bytes(&bytes).expect("sample .ibt should parse");
        assert_eq!(parsed.header.ver, 2);
        assert_eq!(parsed.header.tick_rate, 20);
        assert_eq!(parsed.var_headers.len(), 17);
        assert!(!parsed.meta.steer_force_estimated);
        assert_eq!(parsed.meta.track_name, "Circuit de Spa-Francorchamps");
        assert_eq!(parsed.meta.track_length_meters, 7000.0);
        assert_eq!(parsed.meta.car_name, "Porsche 911 GT3 R (992)");
        assert!(parsed
            .meta
            .missing_optional_channels
            .iter()
            .all(|c| matches!(
                c.as_str(),
                "LatAccel"
                    | "YawRate"
                    | "SessionNum"
                    | "PlayerCarTowTime"
                    | "WindVel"
                    | "WindDir"
                    | "YawNorth"
            )));
        assert!(parsed.channels.sample_count > 10_000);
    }

    #[test]
    fn analyzes_stint_filters_outlap_and_incident_and_ranks_corners() {
        let bytes = generate_sample_ibt_bytes(20);
        let parsed = parse_ibt_bytes(&bytes).unwrap();
        let debrief = analyze_ibt(&parsed);

        assert_eq!(debrief.laps.len(), 9);
        assert_eq!(debrief.clean_lap_count, 7);
        assert!(!debrief.laps[0].is_clean); // outlap
        assert!(!debrief.laps[5].is_clean); // incident lap
        assert!(debrief.theoretical_best_sec.unwrap() <= debrief.best_clean_lap_sec.unwrap());
        assert!(debrief.segments.len() >= 5);
        assert!(debrief.track_outline.is_some());
        assert!(debrief.envelope.is_some());

        // Dynamic ref lap switch
        let alt_ref = debrief
            .laps
            .iter()
            .find(|l| l.is_clean && Some(l.lap_number) != debrief.default_ref_lap)
            .unwrap()
            .lap_number;
        let clean_nums: Vec<i32> = debrief
            .laps
            .iter()
            .filter(|l| l.is_clean)
            .map(|l| l.lap_number)
            .collect();
        let (segs, _, _) = compute_segments_and_envelope(
            &debrief.resampled_laps,
            alt_ref,
            &clean_nums,
            &debrief.turns,
            debrief.meta.track_length_meters,
        );
        assert!(segs.len() >= 5);
    }

    #[test]
    fn recovers_when_record_count_zero_and_rejects_corrupt_files() {
        assert!(parse_ibt_bytes(&[0u8; 64]).is_err());

        let mut bytes = generate_sample_ibt_bytes(15);
        // Zero out sessionRecordCount at offset 140 (sim crash fallback)
        bytes[140..144].copy_from_slice(&0i32.to_le_bytes());
        let parsed = parse_ibt_bytes(&bytes).expect("should recover record count from length");
        assert!(parsed.channels.sample_count > 5_000);
        let d = analyze_ibt(&parsed);
        assert_eq!(d.clean_lap_count, 7);
    }

    #[test]
    fn garage61_id_extraction_csv_import_and_reference_overlay() {
        use crate::debrief::garage61::{extract_lap_id, lap_to_g61_csv};

        assert_eq!(
            extract_lap_id("https://garage61.net/app/driving/laps/01J9ABC123?tab=telemetry")
                .unwrap(),
            "01J9ABC123"
        );
        assert_eq!(extract_lap_id("01J9ABC123").unwrap(), "01J9ABC123");
        assert!(extract_lap_id("").is_err());

        // Export two laps from our sample stint as Garage 61 CSV and re-import them
        let bytes = generate_sample_ibt_bytes(20);
        let parsed = parse_ibt_bytes(&bytes).unwrap();
        let mut debrief = analyze_ibt(&parsed);
        let lap3_csv = lap_to_g61_csv(&debrief.resampled_laps[&3]);
        let lap7_csv = lap_to_g61_csv(&debrief.resampled_laps[&7]);

        let g61_debrief = analyze_g61_csv_laps(
            &[
                ("Spa L3".to_string(), lap3_csv.clone()),
                ("Spa L7".to_string(), lap7_csv),
            ],
            7000.0,
        )
        .expect("Garage 61 CSV laps should parse");
        assert_eq!(g61_debrief.laps.len(), 2);
        assert!(g61_debrief.segments.len() >= 5);
        assert!(g61_debrief.meta.steer_force_estimated);
        let peak_force = g61_debrief.resampled_laps[&1]
            .steer_force_nm
            .iter()
            .map(|v| v.abs())
            .fold(0.0f32, f32::max);
        assert!(
            peak_force > 5.0,
            "Estimated steer force should be non-trivial"
        );

        // Overlay Garage 61 CSV as reference onto existing .ibt stint
        let ref_num = overlay_g61_reference_lap(&mut debrief, &lap3_csv)
            .expect("G61 reference overlay should succeed");
        assert_eq!(ref_num, G61_LAP);
        // One row before the line and one after the next: the same lap.
        let lines: Vec<&str> = lap3_csv.lines().collect();
        let mut over = vec![lines[0], lines[lines.len() - 2], lines[1]];
        over.extend(&lines[2..]);
        over.push(lines[2]);
        let time = |d: &crate::debrief::ibt::types::DebriefAnalysis| {
            let l = d.laps.iter().find(|l| l.lap_number == G61_LAP).unwrap();
            l.lap_time_sec
        };
        let expected = time(&debrief);
        overlay_g61_reference_lap(&mut debrief, &over.join("\n")).unwrap();
        assert!((time(&debrief) - expected).abs() < 0.05);
        // The same lap, as if driven one degree further north.
        let north = lap3_csv.lines().enumerate().map(|(i, line)| {
            let lat = if i == 0 { "Lat,Lon" } else { "51.0,6.0" };
            format!("{line},{lat}")
        });
        let north = north.collect::<Vec<_>>().join("\n");
        for lap in debrief.resampled_laps.values_mut() {
            lap.pos = Some(vec![[50.0, 6.0]; lap.bins]);
        }
        assert!(overlay_g61_reference_lap(&mut debrief, &north).is_err());
        let cut = lap3_csv.lines().count() * 96 / 100;
        let cut: Vec<&str> = lap3_csv.lines().take(cut).collect();
        assert!(overlay_g61_reference_lap(&mut debrief, &cut.join("\n")).is_err());
        assert!(debrief.resampled_laps.contains_key(&G61_LAP));
        assert_eq!(debrief.default_ref_lap, Some(G61_LAP));

        use crate::debrief::garage61::parse_g61_laps_json;
        let sample_json = r#"{"items":[{"id":"01LAP","lapTime":133.133,"lapNumber":3,"clean":true,"car":{"name":"Porsche 911 GT3 R (992)"},"track":{"name":"Circuit de Spa-Francorchamps","variant":"Grand Prix Pits"},"startTime":"2026-12-14T20:00:00Z"}],"total":1}"#;
        let listed = parse_g61_laps_json(sample_json).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "01LAP");
        assert_eq!(listed[0].track_name, "Circuit de Spa-Francorchamps");
    }

    #[test]
    fn unfinished_laps_never_become_the_reference() {
        let base = parse_ibt_bytes(&generate_sample_ibt_bytes(20)).unwrap();
        let mut cut = base.clone();
        let last = *base.channels.lap.last().unwrap();
        let first = cut.channels.lap.iter().position(|&l| l == last).unwrap();
        let half = first + (cut.channels.sample_count - first) / 2;
        cut.channels = base.channels.slice(0..half);
        // Nothing is clean, so any complete lap may serve, but not the half-driven one.
        cut.channels.incident_count = (0..half as i32).collect();
        let a = analyze_ibt(&cut);
        assert_eq!(a.clean_lap_count, 0);
        assert!(
            a.default_ref_lap.is_some_and(|l| l != last),
            "{:?}",
            a.default_ref_lap
        );
    }

    #[test]
    fn a_lap_counter_that_never_moves_still_splits_into_laps() {
        let base = parse_ibt_bytes(&generate_sample_ibt_bytes(20)).unwrap();
        let mut stuck = base.clone();
        stuck.channels.lap.fill(0);
        let (a, b) = (analyze_ibt(&base), analyze_ibt(&stuck));
        assert!(b.laps.len() >= 3);
        assert_eq!(a.laps.len(), b.laps.len());
    }

    #[test]
    fn laps_are_timed_from_line_to_line() {
        let mut p = parse_ibt_bytes(&generate_sample_ibt_bytes(20)).unwrap();
        // 20 s laps at a steady 30 Hz and constant speed, the line falling between two samples.
        let n = p.channels.sample_count;
        for i in 0..n {
            let laps = (i as f64 + 0.3) / 600.0;
            p.channels.session_time[i] = i as f64 / 30.0;
            p.channels.lap[i] = laps as i32 + 1;
            p.channels.lap_dist_pct[i] = laps.fract() as f32;
            p.channels.tow_time[i] = 0.0;
        }
        let a = analyze_ibt(&p);
        let whole = &a.laps[..a.laps.len() - 1];
        assert!(whole.len() > 3);
        for l in whole {
            assert!((l.lap_time_sec - 20.0).abs() < 1e-3, "{}", l.lap_time_sec);
            let t = &a.resampled_laps[&l.lap_number].elapsed_time;
            assert_eq!(t[0], 0.0);
            assert!((t[t.len() - 1] - 20.0).abs() < 1e-3);
        }
    }

    #[test]
    fn debrief_and_coach_number_the_turns_alike() {
        use crate::telemetry::{detect_corners, parse_g61_csv, DEFAULT_CORNER_MIN_LAT_G};
        let a = analyze_ibt(&parse_ibt_bytes(&generate_sample_ibt_bytes(60)).unwrap());
        let lap = &a.resampled_laps[&a.default_ref_lap.unwrap()];
        let csv = overlay_lap::lap_csv(lap);
        let corners = detect_corners(
            &parse_g61_csv(csv.as_bytes(), 60.0).unwrap(),
            DEFAULT_CORNER_MIN_LAT_G,
        );
        let mut matched = 0;
        for s in &a.segments {
            let here = corners
                .iter()
                .find(|c| c.start_pct <= s.apex_pct && s.apex_pct <= c.end_pct);
            if let Some(c) = here {
                matched += 1;
                // "T5", "T5a" or "T5–6"
                let turns: Vec<usize> = s
                    .label
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|n| n.parse().ok())
                    .collect();
                assert!(
                    (turns[0]..=turns[turns.len() - 1]).contains(&c.turn),
                    "{} at {:.3} is the coach's T{}",
                    s.label,
                    s.apex_pct,
                    c.turn
                );
            }
        }
        assert!(matched > 0);
    }

    #[test]
    fn a_picked_lap_keeps_its_abs_or_says_it_has_none() {
        use crate::telemetry::parse_g61_csv;
        let a = analyze_ibt(&parse_ibt_bytes(&generate_sample_ibt_bytes(20)).unwrap());
        let mut lap = a.resampled_laps[&a.default_ref_lap.unwrap()].clone();
        let read = |lap: &crate::debrief::ibt::types::ResampledLap| {
            parse_g61_csv(overlay_lap::lap_csv(lap).as_bytes(), 60.0).unwrap()
        };
        lap.abs_active = None;
        assert!(read(&lap).iter().all(|s| s.abs_active.is_none()));
        lap.abs_active = Some((0..lap.bins).map(|b| b == 5).collect());
        let s = read(&lap);
        assert_eq!(
            (s[5].abs_active, s[6].abs_active),
            (Some(true), Some(false))
        );
    }

    #[test]
    fn sessions_tows_and_unfinished_laps() {
        use crate::debrief::garage61::{fastest_with_telemetry, G61LapSummary};
        use crate::debrief::ibt::analyzer::analyze_sessions;
        use crate::debrief::ibt::parser::extract_session_types;
        use crate::debrief::ibt::types::LapExcludeReason as R;

        let yaml = "WeekendInfo:\n TrackName: x\nSessionInfo:\n Sessions:\n - SessionNum: 0\n   SessionType: Practice\n - SessionNum: 1\n   SessionType: Lone Qualify\n - SessionNum: 2\n   SessionType: Race\nDriverInfo:\n DriverCarIdx: 0\n";
        assert_eq!(
            extract_session_types(yaml),
            vec![
                (0, "Practice".into()),
                (1, "Lone Qualify".into()),
                (2, "Race".into())
            ]
        );

        let base = parse_ibt_bytes(&generate_sample_ibt_bytes(20)).unwrap();
        let reasons = |p: &crate::debrief::ibt::types::ParsedIbt, lap: i32| {
            analyze_ibt(p)
                .laps
                .iter()
                .find(|l| l.lap_number == lap)
                .unwrap()
                .exclude_reasons
                .clone()
        };
        let clean_lap = analyze_ibt(&base)
            .laps
            .iter()
            .filter(|l| l.is_clean)
            .map(|l| l.lap_number)
            .nth(1)
            .unwrap();
        let lap_idx: Vec<usize> = (0..base.channels.sample_count)
            .filter(|&i| base.channels.lap[i] == clean_lap)
            .collect();
        let mid = lap_idx[lap_idx.len() / 2];

        // Tow (PlayerCarTowTime > 0): excluded as TOW, not mislabelled as DNF/pit.
        let mut towed = base.clone();
        for i in mid..mid + 5 {
            towed.channels.tow_time[i] = 12.0;
        }
        assert_eq!(reasons(&towed, clean_lap), vec![R::Towed]);

        // Reset/teleport without the tow channel: LapDistPct jumps mid-lap.
        let mut reset = base.clone();
        for &i in lap_idx.iter().filter(|&&i| i >= mid) {
            reset.channels.lap_dist_pct[i] = (reset.channels.lap_dist_pct[i] + 0.2).min(0.999);
        }
        assert!(reasons(&reset, clean_lap).contains(&R::Towed));

        // Quit to garage mid-lap (recording ends on track): DNF, not an in-lap.
        let mut quit = base.clone();
        quit.channels = base.channels.slice(0..mid);
        let last = analyze_ibt(&quit).laps.last().unwrap().clone();
        assert_eq!(last.lap_number, clean_lap);
        assert_eq!(last.exclude_reasons, vec![R::Partial]);
        assert_eq!(R::Partial.badge(), "DNF");
        // Also when only the last few percent are missing: its short time must not win.
        let nearly = lap_idx[lap_idx.len() * 97 / 100];
        quit.channels = base.channels.slice(0..nearly);
        let last = analyze_ibt(&quit).laps.last().unwrap().clone();
        assert_eq!(last.exclude_reasons, vec![R::Partial]);
        // The pits don't make it a full lap either.
        *quit.channels.on_pit_road.last_mut().unwrap() = 1;
        let last = analyze_ibt(&quit).laps.last().unwrap().clone();
        assert_eq!(last.exclude_reasons, vec![R::Inlap, R::Partial]);

        // Driven again under the same number after a reset (-1 off track): the full lap stays.
        let mut again = base.clone();
        let first: Vec<usize> = (0..lap_idx[0])
            .filter(|&i| base.channels.lap[i] == clean_lap - 1)
            .collect();
        let (attempt, _) = first.split_at(first.len() / 2);
        for (k, &i) in attempt.iter().enumerate() {
            again.channels.lap[i] = clean_lap;
            if k > attempt.len() - 20 {
                again.channels.lap_dist_pct[i] = -1.0;
            }
        }
        assert_eq!(reasons(&again, clean_lap), vec![]);

        // Practice + race in one file: analysed separately, race lap 1 flagged START.
        let mut multi = base.clone();
        let split = lap_idx[0];
        for i in split..multi.channels.sample_count {
            multi.channels.session_num[i] = 2;
            multi.channels.lap[i] -= clean_lap - 1;
        }
        multi.meta.session_types = vec![(0, "Practice".into()), (2, "Race".into())];
        let sessions = analyze_sessions(&multi);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].meta.session_type, "Practice");
        assert_eq!(sessions[1].meta.session_type, "Race");
        assert!(sessions[0].laps.iter().all(|l| l.lap_number < clean_lap));
        let race_first = &sessions[1].laps[0];
        assert_eq!(race_first.lap_number, 1);
        assert!(race_first.exclude_reasons.contains(&R::Start) && !race_first.is_clean);
        assert_eq!(
            sessions[0].laps.len() + sessions[1].laps.len(),
            analyze_ibt(&base).laps.len()
        );

        // Slipstream vs better exit, on physics-built straights (bins 200..600 flat out, 2 m
        // each): a = P/v - K·v² with GT-like power and drag, `power` and `drag` scaling them.
        // A better exit starts the straight faster with the same car; a tow has less drag.
        // Only the tow may be flagged.
        let straight_lap =
            |n: i32, v_entry_kph: f64, power: f64, drag: f64, p_base: f64, head: f64| {
                let bins = crate::debrief::ibt::analyzer::RESAMPLE_BINS;
                let dx = 2.0; // metres per bin
                let k = 3.5e-4 * drag;
                let p = p_base * power;
                let mut speed = vec![0.0f32; bins];
                let mut thr = vec![30.0f32; bins];
                let mut t = vec![0.0f32; bins];
                let mut v = v_entry_kph / 3.6;
                for b in 0..bins {
                    if (200..600).contains(&b) {
                        thr[b] = 100.0;
                        // Two half steps of dv = a·dt, dt = dx / v.
                        for _ in 0..2 {
                            v += (p / v - k * (v + head).powi(2)) / v * (dx / 2.0);
                        }
                    }
                    speed[b] = (v * 3.6) as f32;
                    if b > 0 {
                        t[b] = t[b - 1] + (dx / v) as f32;
                    }
                }
                let z = vec![0.0f32; bins];
                crate::debrief::ibt::types::ResampledLap {
                    lap_number: n,
                    bins,
                    elapsed_time: t,
                    speed_kph: speed,
                    throttle_pct: thr,
                    brake_pct: z.clone(),
                    steering_deg: z.clone(),
                    steer_force_nm: z.clone(),
                    steer_force_pct: z.clone(),
                    yaw_rate_deg_s: z.clone(),
                    lat_g: z.clone(),
                    balance_deg: None,
                    rotation_deg_s2: z.clone(),
                    rpm: z,
                    gear: vec![4; bins],
                    abs_active: None,
                    pos: None,
                    wind_along_ms: Some(vec![head as f32; bins]),
                }
            };
        // Accelerating straight: ~250 W/kg-class power, ~280 km/h terminal speed.
        let gt_power = 3.5e-4 * (280.0f64 / 3.6).powi(3);
        let mut laps = std::collections::BTreeMap::new();
        for (n, v_exit, power, drag) in [
            (1, 140.0, 1.0, 1.0),
            (2, 141.0, 1.005, 1.0),
            (3, 139.5, 0.995, 1.01),
            (4, 140.5, 1.0, 0.99),
            (5, 152.0, 1.0, 1.0), // much better exit, same car
            (6, 140.0, 1.0, 0.8), // tow: 20 % less drag
            (7, 128.0, 1.0, 1.0), // much worse exit, same car: pulls harder, no tow
        ] {
            laps.insert(n, straight_lap(n, v_exit, power, drag, gt_power, 0.0));
        }
        let hits = crate::debrief::ibt::analyzer::detect_slipstream(&laps, &[1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), vec![6]);
        assert_eq!(R::Slipstream.badge(), "SLIP");

        // Topping out: terminal speed 200 km/h, straights entered at ~197, so the laps only
        // gain 1-2 km/h. A tow (15 % less drag) must be flagged; a better exit or ±1.5 % drag
        // (wind) must not. Timing the last km/h fails here: 1.5 % less drag already gets
        // through it 2-3x quicker, because the car barely accelerates.
        let top_power = 3.5e-4 * (200.0f64 / 3.6).powi(3);
        let topped_lap = |n: i32, v_entry: f64, drag: f64, head: f64| {
            straight_lap(n, v_entry, 1.0, drag, top_power, head)
        };
        let mut laps = std::collections::BTreeMap::new();
        for (n, v_entry, drag, head) in [
            (1, 197.0, 1.0, 0.0),
            (2, 197.4, 1.015, 0.0),
            (3, 196.8, 0.99, 0.0),
            (4, 197.2, 1.0, 0.0),
            (5, 198.3, 1.0, 0.0),   // better exit
            (6, 197.0, 0.985, 0.0), // unrecorded gust: 1.5 % less drag
            (7, 197.1, 0.85, 0.0),  // tow
            (8, 197.0, 1.0, -5.0),  // wind turned: 5 m/s tailwind, in the data
            (9, 197.0, 0.85, 2.0),  // tow into a 2 m/s headwind
        ] {
            laps.insert(n, topped_lap(n, v_entry, drag, head));
        }
        let top: Vec<f32> = laps
            .values()
            .filter(|l| l.lap_number < 7)
            .map(|l| l.speed_kph[599])
            .collect();
        assert!(top.iter().all(|&v| v < 203.0), "near top speed: {top:?}");
        let all = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let flagged =
            |laps: &std::collections::BTreeMap<i32, crate::debrief::ibt::types::ResampledLap>| {
                crate::debrief::ibt::analyzer::detect_slipstream(laps, &all)
                    .iter()
                    .map(|h| h.0)
                    .collect::<Vec<_>>()
            };
        assert_eq!(flagged(&laps), vec![7, 9]);
        // Without wind in the data, the 5 m/s tailwind lap would pass for a tow.
        let mut no_wind = laps.clone();
        for l in no_wind.values_mut() {
            l.wind_along_ms = None;
        }
        assert!(flagged(&no_wind).contains(&8));

        // Garage 61 fast laps: fastest first, hidden telemetry dropped.
        let lap = |id: &str, t: f64, vis: bool| G61LapSummary {
            id: id.into(),
            lap_time_sec: t,
            lap_number: 1,
            clean: true,
            car_name: String::new(),
            track_name: String::new(),
            track_variant: String::new(),
            start_time: String::new(),
            track_id: 1,
            iracing_track: None,
            car_id: 1,
            driver_name: String::new(),
            can_view_telemetry: vis,
            track_temp_c: None,
            fuel_liters: None,
            session: Default::default(),
            session_name: "",
        };
        let fast = fastest_with_telemetry(
            vec![
                lap("a", 42.5, true),
                lap("b", 41.9, false),
                lap("c", 42.1, true),
            ],
            5,
        );
        assert_eq!(
            fast.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(),
            ["c", "a"]
        );
    }
}
