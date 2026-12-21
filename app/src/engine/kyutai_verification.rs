//! Opt-in, deterministic verification through production transcribe/flush.
//! This harness has no policy override and is absent from shipped builds.
use super::*;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

thread_local! {
    static EVENTS: RefCell<Option<BufWriter<File>>> = const { RefCell::new(None) };
}
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum TraceKind {
    Source,
    Eos,
    Tokens,
    Word,
    EndWord,
    State,
}

fn event(kind: TraceKind, mut value: Value) {
    value["event"] = serde_json::to_value(kind).unwrap();
    EVENTS.with(|slot| {
        if let Some(file) = slot.borrow_mut().as_mut() {
            writeln!(file, "{value}").unwrap();
        }
    });
}
pub(super) fn tokens(items: &[moshi::asr::ItemState]) {
    // Moshi's callback runs before forward: selected text is delayed one step.
    event(
        TraceKind::Tokens,
        json!({ "ids":items.iter().map(moshi::asr::ItemState::text_token).collect::<Vec<_>>()}),
    );
}
pub(super) fn mapped(kind: TraceKind, lane: usize, raw: f64, delivered: f64, text: Option<&str>) {
    event(
        kind,
        json!({"lane":lane,"raw":raw,"delivered":delivered,"clamp":delivered-raw,"text":text}),
    );
}
fn normalized(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}
fn planned(intervals: &[(f64, f64)], from: f64, to: f64) -> f64 {
    intervals
        .iter()
        .map(|&(s, e)| (to.min(e) - from.max(s)).max(0.0))
        .sum()
}
fn lcs(reference: &[String], observed: &[String]) -> usize {
    let mut row = vec![0; observed.len() + 1];
    for word in reference {
        let mut previous = 0;
        for (i, value) in observed.iter().enumerate() {
            let saved = row[i + 1];
            row[i + 1] = if word == value {
                previous + 1
            } else {
                row[i + 1].max(row[i])
            };
            previous = saved;
        }
    }
    row[observed.len()]
}

#[derive(Debug, PartialEq, Eq)]
enum ControlFailure {
    Clamp,
    FutureTimestamp,
    Famine,
    IncompleteSource,
    InconsistentCounters,
}

// Pure acceptance verdict. Content alignment remains a reported metric,
// never an arbitrary quality threshold in this integrity control.
fn soft_only_verdict(summary: &Value, expected_samples: usize) -> Result<(), ControlFailure> {
    if summary["clamps"] != 0 {
        return Err(ControlFailure::Clamp);
    }
    if summary["future_times"] != 0 {
        return Err(ControlFailure::FutureTimestamp);
    }
    if !summary["first_15s_famine"].is_null() {
        return Err(ControlFailure::Famine);
    }
    let calls = expected_samples.div_ceil(MIMI_FRAME_SIZE);
    if summary["accepted_samples"] != expected_samples
        || summary["lost_samples"] != 0
        || summary["source_calls"] != calls
    {
        return Err(ControlFailure::IncompleteSource);
    }
    let counts = &summary["phase_counts"];
    let count = |phase: usize, column: usize| counts[phase][column].as_u64().unwrap_or(u64::MAX);
    let words = count(0, 0).saturating_add(count(1, 0));
    let callbacks = count(0, 2).saturating_add(count(1, 2));
    if count(0, 2) != calls as u64
        || summary["step_after_flush"] != callbacks
        || summary["previews"] != words
        || summary["finals"] != words
    {
        return Err(ControlFailure::InconsistentCounters);
    }
    Ok(())
}

#[test]
fn soft_only_verdict_rejects_famine_clamp_future_and_incomplete_traces() {
    // Complete source/flush counters, including a partial final audio frame.
    // Keep this unit fixture independent of archived measurement reports.
    let healthy = json!({
        "clamps": 0,
        "future_times": 0,
        "first_15s_famine": null,
        "accepted_samples": 11_171_296,
        "lost_samples": 0,
        "source_calls": 5819,
        "phase_counts": [[1016, 1014, 5819, 3437], [1, 1, 19, 17]],
        "step_after_flush": 5838,
        "previews": 1017,
        "finals": 1017
    });
    assert_eq!(soft_only_verdict(&healthy, 11_171_296), Ok(()));
    for (key, value, failure) in [
        ("first_15s_famine", json!(20.0), ControlFailure::Famine),
        ("clamps", json!(1), ControlFailure::Clamp),
        ("future_times", json!(1), ControlFailure::FutureTimestamp),
        (
            "accepted_samples",
            json!(1),
            ControlFailure::IncompleteSource,
        ),
        (
            "step_after_flush",
            json!(1),
            ControlFailure::InconsistentCounters,
        ),
    ] {
        let mut broken = healthy.clone();
        broken[key] = value;
        assert_eq!(soft_only_verdict(&broken, 11_171_296), Err(failure));
    }
}

#[test]
#[ignore = "requires Nightly model, ECorp fixture and original E1 baseline artifacts"]
fn language_mismatch_fixture_preserves_text_and_finals() {
    let fixture = PathBuf::from(std::env::var_os("SOUFFLE_VERIFY_FIXTURE").unwrap());
    let model_path = PathBuf::from(std::env::var_os("SOUFFLE_VERIFY_MODEL").unwrap());
    let baseline = PathBuf::from(std::env::var_os("SOUFFLE_VERIFY_BASELINE").unwrap());
    let dir = PathBuf::from(std::env::var_os("SOUFFLE_VERIFY_DIR").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let mut reader = hound::WavReader::open(fixture).unwrap();
    let pcm: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / i16::MAX as f32)
        .collect();
    let mut engine = KyutaiEngine::new();
    engine.load_model(&model_path).unwrap();
    EVENTS.with(|slot| {
        *slot.borrow_mut() = Some(BufWriter::new(
            File::create(dir.join("events.jsonl")).unwrap(),
        ))
    });
    let mut segments = Vec::new();
    let mut accepted = 0;
    let started = std::time::Instant::now();
    for chunk in pcm.chunks(MIMI_FRAME_SIZE) {
        accepted += chunk.len();
        event(
            TraceKind::Source,
            json!({"cursor":accepted as f64 / SAMPLE_RATE as f64}),
        );
        segments.extend(engine.transcribe(chunk, None).unwrap());
    }
    segments.extend(engine.flush().unwrap());
    EVENTS.with(|slot| slot.borrow_mut().take().unwrap().flush().unwrap());
    let expected: Vec<(String, bool)> = std::fs::read_to_string(baseline)
        .unwrap()
        .lines()
        .map(|line| {
            let record: Value = serde_json::from_str(line).unwrap();
            (
                record["segment"]["text"].as_str().unwrap().to_string(),
                record["segment"]["is_final"].as_bool().unwrap(),
            )
        })
        .collect();
    let observed: Vec<_> = segments
        .iter()
        .map(|segment| (segment.text.clone(), segment.is_final))
        .collect();
    assert_eq!(observed, expected);
    let mut clamps = 0;
    let mut future = 0;
    let mut cursor = 0.0;
    for line in std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .lines()
    {
        let record: Value = serde_json::from_str(line).unwrap();
        let kind: TraceKind = serde_json::from_value(record["event"].clone()).unwrap();
        match kind {
            TraceKind::Source => cursor = record["cursor"].as_f64().unwrap(),
            TraceKind::Word | TraceKind::EndWord => {
                clamps += usize::from(record["clamp"].as_f64().unwrap() > 1e-8);
                future += usize::from(record["delivered"].as_f64().unwrap() > cursor + 1e-8);
            }
            TraceKind::Eos | TraceKind::State | TraceKind::Tokens => {}
        }
    }
    assert_eq!(clamps, 0);
    assert_eq!(future, 0);
    let summary = json!({"prior":"Auto","accepted_samples":accepted,"segments":segments.len(),"finals":segments.iter().filter(|segment| segment.is_final).count(),"text_and_final_flags_identical_to_E1_baseline":true,"clamps":clamps,"future_times":future,"wall_seconds":started.elapsed().as_secs_f64()});
    std::fs::write(
        dir.join("summary.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .unwrap();
    println!("{summary}");
    engine.unload_model().unwrap();
}

/// Fixture WAV, model directory and output directory of the SoftOnly
/// benches, or `None` (with the reason on stderr) when any is unavailable.
fn soft_only_inputs() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let (Some(fixture), Some(model), Some(dir)) = (
        var("SOUFFLE_VERIFY_FIXTURE"),
        var("SOUFFLE_VERIFY_MODEL"),
        var("SOUFFLE_VERIFY_DIR"),
    ) else {
        eprintln!(
            "skipped: set SOUFFLE_VERIFY_FIXTURE, SOUFFLE_VERIFY_MODEL and SOUFFLE_VERIFY_DIR"
        );
        return None;
    };
    let required = [
        fixture.clone(),
        fixture.with_extension("timings.tsv"),
        fixture.with_extension("reference.txt"),
    ];
    if let Some(missing) = required.iter().find(|path| !path.is_file()) {
        eprintln!("skipped: missing fixture file {}", missing.display());
        return None;
    }
    Some((fixture, model, dir))
}

/// 24 kHz mono samples and planned speech intervals (seconds) of a fixture.
fn soft_only_fixture(fixture: &Path) -> (Vec<f32>, Vec<(f64, f64)>) {
    let mut reader = hound::WavReader::open(fixture).unwrap();
    assert_eq!(reader.spec().sample_rate, SAMPLE_RATE);
    assert_eq!(reader.spec().channels, 1);
    let pcm: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / i16::MAX as f32)
        .collect();
    let intervals = std::fs::read_to_string(fixture.with_extension("timings.tsv"))
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| {
            let columns: Vec<_> = line.split('\t').collect();
            (
                columns[1].parse::<usize>().unwrap() as f64 / SAMPLE_RATE as f64,
                columns[2].parse::<usize>().unwrap() as f64 / SAMPLE_RATE as f64,
            )
        })
        .collect();
    (pcm, intervals)
}

fn soft_only_engine(model_path: &Path) -> KyutaiEngine {
    let mut engine = KyutaiEngine::new();
    engine.load_model(model_path).unwrap();
    assert!(matches!(
        engine.model.as_ref().unwrap().device,
        Device::Metal(_)
    ));
    engine
}

/// One full production SoftOnly pass over a fixture, traced into `dir`.
/// Returns the summary (also written to `dir/summary.json`) and the final
/// transcript.
fn soft_only_run(
    engine: &mut KyutaiEngine,
    fixture: &Path,
    pcm: &[f32],
    intervals: &[(f64, f64)],
    dir: &Path,
) -> (Value, String) {
    std::fs::create_dir_all(dir).unwrap();
    let duration = pcm.len() as f64 / SAMPLE_RATE as f64;
    // moshi's step counter survives the between-session soft reset.
    let first_step = engine.model.as_ref().unwrap().state.model_step_idx();
    EVENTS.with(|slot| {
        *slot.borrow_mut() = Some(BufWriter::new(
            File::create(dir.join("events.jsonl")).unwrap(),
        ))
    });
    let started = std::time::Instant::now();
    let mut accepted = 0;
    let mut segments_file = BufWriter::new(File::create(dir.join("segments.jsonl")).unwrap());
    let mut transcript = String::new();
    let mut previews = 0;
    let mut finals = 0;
    for chunk in pcm.chunks(MIMI_FRAME_SIZE) {
        accepted += chunk.len();
        let cursor = accepted as f64 / SAMPLE_RATE as f64;
        event(
            TraceKind::Source,
            json!({"cursor":cursor,"samples":chunk.len(),"rms":pcm_rms(chunk)}),
        );
        for segment in engine.transcribe(chunk, None).unwrap() {
            if segment.is_final {
                finals += 1;
                transcript.push_str(&segment.text);
                transcript.push(' ');
            } else {
                previews += 1;
            }
            writeln!(
                segments_file,
                "{}",
                json!({"phase":"source","cursor":cursor,"segment":segment})
            )
            .unwrap();
        }
        let m = engine.model.as_ref().unwrap();
        event(
            TraceKind::State,
            json!({"step":m.state.model_step_idx(),"frames":m.frames_since_refresh,"refreshes":m.refresh_count,"origin":m.epoch_origin_seconds}),
        );
    }
    event(
        TraceKind::Eos,
        json!({"cursor":duration,"accepted":accepted,"dropped_samples":0,"added_source_silence":0}),
    );
    for segment in engine.flush().unwrap() {
        if segment.is_final {
            finals += 1;
            transcript.push_str(&segment.text);
            transcript.push(' ');
        } else {
            previews += 1;
        }
        writeln!(
            segments_file,
            "{}",
            json!({"phase":"flush","cursor":duration,"segment":segment})
        )
        .unwrap();
    }
    segments_file.flush().unwrap();
    EVENTS.with(|slot| {
        slot.borrow_mut().take().unwrap().flush().unwrap();
    });
    let elapsed = started.elapsed().as_secs_f64();
    let mut cursor = 0.0;
    let mut phase = 0;
    let mut counts = [[0usize; 4]; 2]; // Word, EndWord, callback, delimiter token
    let mut bins = vec![[0usize; 3]; (duration / 15.0).ceil() as usize]; // Words, callbacks, delimiters
    let mut last_word = 0.0;
    let mut last_lexical = 0.0;
    let mut previous_word = Vec::new();
    let mut max_gap = 0f64;
    let mut first_famine = None;
    let mut clamps = 0;
    let mut future = 0;
    let mut max_non_delimiter = 0;
    let mut non_delimiter = 0;
    let mut repeated = 0;
    let mut max_repeated = 0;
    let mut previous_token = None;
    let mut active_seconds = 0.0;
    for line in std::fs::read_to_string(dir.join("events.jsonl"))
        .unwrap()
        .lines()
    {
        let e: Value = serde_json::from_str(line).unwrap();
        let bin = ((cursor / 15.0) as usize).min(bins.len() - 1);
        let kind: TraceKind = serde_json::from_value(e["event"].clone()).unwrap();
        match kind {
            TraceKind::Source => {
                cursor = e["cursor"].as_f64().unwrap();
                if e["rms"].as_f64().unwrap() >= ENERGY_PAUSE_RMS as f64 {
                    active_seconds += e["samples"].as_u64().unwrap() as f64 / SAMPLE_RATE as f64;
                }
            }
            TraceKind::Eos => phase = 1,
            TraceKind::Tokens => {
                counts[phase][2] += 1;
                if phase == 0 {
                    bins[bin][1] += 1;
                }
                let token = e["ids"][0].as_u64().unwrap();
                // Moshi's ASR assembler closes words on ids 0 and 3.
                if token == 0 || token == 3 {
                    counts[phase][3] += 1;
                    non_delimiter = 0;
                    repeated = 0;
                    if phase == 0 {
                        bins[bin][2] += 1;
                    }
                } else {
                    non_delimiter += 1;
                    repeated = if previous_token == Some(token) {
                        repeated + 1
                    } else {
                        1
                    };
                }
                max_non_delimiter = max_non_delimiter.max(non_delimiter);
                max_repeated = max_repeated.max(repeated);
                previous_token = Some(token);
            }
            TraceKind::Word | TraceKind::EndWord => {
                let is_word = kind == TraceKind::Word;
                counts[phase][usize::from(!is_word)] += 1;
                clamps += usize::from(e["clamp"].as_f64().unwrap() > 1e-8);
                future += usize::from(e["delivered"].as_f64().unwrap() > cursor + 1e-8);
                if is_word && phase == 0 {
                    bins[bin][0] += 1;
                    last_word = cursor;
                    let word = normalized(e["text"].as_str().unwrap());
                    if !word.is_empty() && word != previous_word {
                        max_gap = max_gap.max(planned(intervals, last_lexical, cursor));
                        last_lexical = cursor;
                        previous_word = word;
                    }
                }
            }
            TraceKind::State => {}
        }
        if phase == 0 && first_famine.is_none() && planned(intervals, last_lexical, cursor) >= 15.0
        {
            first_famine = Some(cursor);
        }
    }
    max_gap = max_gap.max(planned(intervals, last_lexical, duration));
    let reference_text = std::fs::read_to_string(fixture.with_extension("reference.txt")).unwrap();
    let reference = normalized(&reference_text);
    let observed = normalized(&transcript);
    let aligned = lcs(&reference, &observed);
    let sentinels = [
        "azur",
        "cuivre",
        "corail",
        "ivoire",
        "olive",
        "indigo",
        "ambre",
        "jade",
        "nacre",
        "turquoise",
        "grenat",
        "argent",
        "bronze",
        "cobalt",
        "rubis",
        "saphir",
        "émeraude",
        "cristal",
    ];
    let missing_sentinels: Vec<_> = sentinels
        .iter()
        .filter(|word| !observed.iter().any(|value| value == **word))
        .collect();
    let model = engine.model.as_ref().unwrap();
    let summary = json!({"policy":"production SoftOnly, no override","prior":"Fr","temperature":0.0,"backend":"Metal","dtype":format!("{:?}",model.device.bf16_default_to_f32()),"context":model.config.context,"audio_seconds":duration,"planned_speech_seconds":planned(intervals,0.0,duration),"accepted_samples":accepted,"lost_samples":0,"source_calls":pcm.chunks(MIMI_FRAME_SIZE).len(),"refreshes":model.refresh_count,"step_after_flush":model.state.model_step_idx() - first_step,"frames_after_flush":model.frames_since_refresh,"origins":model.epoch_origin_seconds,"previews":previews,"finals":finals,"phase_counts":counts,"phase_columns":["Word","EndWord","callback","delimiter"],"bins_15s":bins,"bin_columns":["Word","callback","delimiter"],"clamps":clamps,"future_times":future,"last_source_word_cursor":last_word,"last_lexical_cursor":last_lexical,"first_15s_famine":first_famine,"max_planned_lexical_gap":max_gap,"active_rms_seconds":active_seconds,"max_non_delimiter_run":max_non_delimiter,"max_repeated_non_delimiter_token":max_repeated,"reference_words":reference.len(),"transcript_words":observed.len(),"lcs_matched_reference_words":aligned,"unmatched_reference_words":reference.len()-aligned,"missing_sentinels":missing_sentinels,"lexical_alignment_limit":"LCS is content screening, not phoneme alignment or WER","token_limit":"callback observes previous selection, final selected token not observable","wall_seconds":elapsed});
    std::fs::write(
        dir.join("summary.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .unwrap();
    println!("{summary}");
    (summary, transcript)
}

#[test]
#[ignore = "requires local Nightly weights and long fixture; one Metal job at a time"]
fn soft_only_full_fixture() {
    crate::debug::set_transcription_debug(false);
    let Some((fixture, model_path, dir)) = soft_only_inputs() else {
        return;
    };
    let (pcm, intervals) = soft_only_fixture(&fixture);
    assert_eq!(intervals.len(), 18);
    assert!(pcm.len() as f64 / SAMPLE_RATE as f64 > 460.0);
    let mut engine = soft_only_engine(&model_path);
    let (summary, _) = soft_only_run(&mut engine, &fixture, &pcm, &intervals, &dir);
    // Evidence is on disk before any integrity assertion can fail.
    assert_eq!(soft_only_verdict(&summary, pcm.len()), Ok(()));
    engine.unload_model().unwrap();
}

/// Two complete SoftOnly passes over the same fixture on one engine, with
/// the between-session reset the app performs: each pass must pass the
/// integrity verdict, and the second must reproduce the first (transcript,
/// refreshes and their origins, Word/delimiter counts), so no KV or
/// bookkeeping state leaks from one long session into the next.
#[test]
#[ignore = "requires local Nightly weights and long fixture; one Metal job at a time"]
fn soft_only_full_fixture_twice() {
    crate::debug::set_transcription_debug(false);
    let Some((fixture, model_path, dir)) = soft_only_inputs() else {
        return;
    };
    let (pcm, intervals) = soft_only_fixture(&fixture);
    let mut engine = soft_only_engine(&model_path);
    let mut runs = Vec::new();
    for run in 1..=2 {
        if run > 1 {
            engine.reset_state().unwrap();
        }
        let run_dir = dir.join(format!("run-{run}"));
        let (summary, transcript) =
            soft_only_run(&mut engine, &fixture, &pcm, &intervals, &run_dir);
        assert_eq!(
            soft_only_verdict(&summary, pcm.len()),
            Ok(()),
            "run {run}, evidence in {}",
            run_dir.display()
        );
        runs.push((summary, transcript));
    }
    let [(first, first_text), (second, second_text)] = &runs[..] else {
        unreachable!()
    };
    assert_eq!(second_text, first_text, "run 2 transcript diverged");
    for key in [
        "refreshes",
        "origins",
        "phase_counts",
        "clamps",
        "future_times",
    ] {
        assert_eq!(second[key], first[key], "run 2 diverged on {key}");
    }
    println!(
        "two runs identical: {} refreshes each, {} finals",
        first["refreshes"], first["finals"]
    );
    engine.unload_model().unwrap();
}

/// Kyutai weights for the session-reset checks: `SOUFFLE_VERIFY_MODEL` when
/// set, otherwise the app's own downloaded Kyutai model directory.
fn session_reset_model_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SOUFFLE_VERIFY_MODEL") {
        return PathBuf::from(dir);
    }
    let profile = crate::engine::resolve_transcription_profile(
        Some(crate::engine::KYUTAI_ENGINE_ID),
        Some(crate::engine::KYUTAI_MODEL_ID),
        Some(crate::engine::CANDLE_BACKEND_ID),
    )
    .unwrap();
    assert!(
        crate::models::model_exists(&profile),
        "Kyutai model missing. Download it in the app or set SOUFFLE_VERIFY_MODEL."
    );
    crate::models::model_dir(&profile)
}

/// A committed 24 kHz mono SOU-184 meeting clip.
fn sou_184_clip(name: &str) -> Vec<f32> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/audio/sou-184")
        .join(format!("{name}.wav"));
    let mut reader = hound::WavReader::open(&path).unwrap();
    assert_eq!(reader.spec().sample_rate, SAMPLE_RATE);
    assert_eq!(reader.spec().channels, 1);
    reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / i16::MAX as f32)
        .collect()
}

/// One dictation session through production transcribe/flush; finals only.
fn session_finals(engine: &mut KyutaiEngine, pcm: &[f32]) -> Vec<TranscriptionSegment> {
    let mut segments = Vec::new();
    for chunk in pcm.chunks(MIMI_FRAME_SIZE) {
        segments.extend(engine.transcribe(chunk, None).unwrap());
    }
    segments.extend(engine.flush().unwrap());
    segments.retain(|segment| segment.is_final);
    segments
}

#[test]
#[ignore = "loads the real Kyutai model; one Metal job at a time"]
fn back_to_back_sessions_match_a_fresh_engine() {
    crate::debug::set_transcription_debug(false);
    // Speech from its first seconds.
    let pcm = sou_184_clip("ecorp-q4-close");
    let mut engine = KyutaiEngine::new();
    engine.load_model(&session_reset_model_dir()).unwrap();
    let device = engine.model.as_ref().unwrap().device.clone();

    // Session 1 runs on the freshly loaded engine: the reference.
    let fresh = session_finals(&mut engine, &pcm);
    assert!(!fresh.is_empty(), "fresh engine produced no final segment");
    assert!(
        fresh[0].start_time < 5.0,
        "clip speech starts within seconds, first word at {:.2}",
        fresh[0].start_time
    );
    let texts = |segments: &[TranscriptionSegment]| {
        segments
            .iter()
            .map(|segment| segment.text.clone())
            .collect::<Vec<_>>()
    };

    for session in 2..=3 {
        let started = std::time::Instant::now();
        engine.reset_state().unwrap();
        let reset_ms = started.elapsed().as_millis();
        assert!(
            engine.model.as_ref().unwrap().device.same_device(&device),
            "session {session}: a same-lane reset must not rebuild the Metal device"
        );
        let again = session_finals(&mut engine, &pcm);
        assert_eq!(
            texts(&again),
            texts(&fresh),
            "session {session}: text must match a fresh engine"
        );
        // The timeline restarts at zero: the first word lands where it did on
        // the fresh engine, not after the previous session's audio.
        assert!(
            (again[0].start_time - fresh[0].start_time).abs() < 1e-6,
            "session {session}: first word at {:.3}, fresh engine at {:.3}",
            again[0].start_time,
            fresh[0].start_time
        );
        for (index, (observed, reference)) in again.iter().zip(&fresh).enumerate() {
            assert!(
                (observed.start_time - reference.start_time).abs() < 1e-6
                    && (observed.end_time - reference.end_time).abs() < 1e-6,
                "session {session}: segment {index} {:?} timed {:.3}-{:.3}, fresh {:.3}-{:.3}",
                observed.text,
                observed.start_time,
                observed.end_time,
                reference.start_time,
                reference.end_time
            );
        }
        assert!(
            again
                .windows(2)
                .all(|pair| pair[1].start_time >= pair[0].start_time),
            "session {session}: start times must be monotone"
        );
        println!(
            "session {session}: soft reset {reset_ms} ms, {} finals identical to fresh",
            again.len()
        );
    }
    engine.unload_model().unwrap();
}

#[test]
#[ignore = "loads the real Kyutai model; one Metal job at a time"]
fn reset_session_bookkeeping_restores_fresh_values_and_lane_changes_rebuild() {
    crate::debug::set_transcription_debug(false);
    let mut engine = KyutaiEngine::new();
    engine.load_model(&session_reset_model_dir()).unwrap();
    // Some real decoding so the moshi state and word buffers are dirty.
    // Speech from its first seconds.
    let pcm = sou_184_clip("ecorp-q4-close");
    for chunk in pcm[..SAMPLE_RATE as usize * 8].chunks(MIMI_FRAME_SIZE) {
        engine.transcribe(chunk, None).unwrap();
    }

    let assert_fresh = |model: &LoadedModel, lanes: usize| {
        assert!(model.integrity.ensure_ready().is_ok());
        assert!(model.completed_salvage.is_empty());
        assert!(model.prefix_pending);
        assert_eq!(model.time_offset_seconds, vec![0.0; lanes]);
        assert_eq!(model.epoch_origin_seconds, vec![0.0; lanes]);
        assert_eq!(model.frames_since_lane_reset, vec![0; lanes]);
        assert_eq!(model.pause_refresh_consumed, vec![false; lanes]);
        assert_eq!(model.last_emitted_start, vec![0.0; lanes]);
        assert_eq!(model.frames_since_refresh, 0);
        assert_eq!(model.refresh_count, 0);
        assert_eq!(model.vad_pause_streak, vec![0; lanes]);
        assert_eq!(model.pending_words.len(), lanes);
        assert!(model.pending_words.iter().all(Option::is_none));
        assert!(model.orphaned_words.is_empty());
        assert_eq!(FRAME_COUNT.load(Ordering::Relaxed), 0);
        assert!(DEBUG_SAMPLES.lock().unwrap().is_none());
    };

    {
        let model = engine.model.as_mut().unwrap();
        model.integrity = ModelIntegrity::Invalid;
        model.completed_salvage.push(TranscriptionSegment {
            text: "salvaged".into(),
            start_time: 1.0,
            end_time: 1.5,
            is_final: true,
            language: None,
            confidence: None,
            speaker: None,
        });
        model.prefix_pending = false;
        model.time_offset_seconds = vec![0.4];
        model.epoch_origin_seconds = vec![12.0];
        model.frames_since_lane_reset = vec![90];
        model.pause_refresh_consumed = vec![true];
        model.last_emitted_start = vec![7.5];
        model.frames_since_refresh = 100;
        model.refresh_count = 3;
        model.vad_pause_streak = vec![4];
        let word = PendingWord {
            text: "pending".into(),
            start_time: 7.5,
            language: None,
            speaker: None,
        };
        model.pending_words = vec![Some(word.clone())];
        model.orphaned_words = vec![word];
        FRAME_COUNT.store(42, Ordering::Relaxed);
        *DEBUG_SAMPLES.lock().unwrap() = Some(vec![0.1]);

        model.reset_session_bookkeeping(1);
        assert_fresh(model, 1);
    }

    // Dictation -> diarized meeting: two lanes need a new State, hence a
    // full rebuild on a new Metal device, with bookkeeping sized for both.
    let device = engine.model.as_ref().unwrap().device.clone();
    engine.set_diarization(true);
    engine.reset_state().unwrap();
    let model = engine.model.as_ref().unwrap();
    assert_eq!(model.state.batch_size(), 2);
    assert!(!model.device.same_device(&device));
    assert_fresh(model, 2);

    // Same lane count again: soft reset, device kept.
    let device = model.device.clone();
    engine.reset_state().unwrap();
    let model = engine.model.as_ref().unwrap();
    assert_eq!(model.state.batch_size(), 2);
    assert!(model.device.same_device(&device));
    assert_fresh(model, 2);

    // An invalidated model never takes the soft path.
    engine.model.as_mut().unwrap().integrity = ModelIntegrity::Invalid;
    engine.reset_state().unwrap();
    let model = engine.model.as_ref().unwrap();
    assert!(!model.device.same_device(&device));
    assert_fresh(model, 2);

    // And back to dictation: rebuilt to a single lane.
    let device = model.device.clone();
    engine.set_diarization(false);
    engine.reset_state().unwrap();
    let model = engine.model.as_ref().unwrap();
    assert_eq!(model.state.batch_size(), 1);
    assert!(!model.device.same_device(&device));
    assert_fresh(model, 1);
    engine.unload_model().unwrap();
}

/// Diarized finals of a Me/Them pair fed `frames_per_call` Mimi frames per
/// `transcribe_dual` call, from a reset session through flush.
fn dual_finals(
    engine: &mut KyutaiEngine,
    me: &[f32],
    them: &[f32],
    frames_per_call: usize,
) -> Vec<TranscriptionSegment> {
    engine.reset_state().unwrap();
    let samples = frames_per_call * MIMI_FRAME_SIZE;
    let mut segments = Vec::new();
    for (me, them) in me.chunks(samples).zip(them.chunks(samples)) {
        segments.extend(engine.transcribe_dual(me, them).unwrap());
    }
    segments.extend(engine.flush().unwrap());
    segments.retain(|segment| segment.is_final);
    segments
}

/// Paired chunks of 1, 6, 7 and 10 frames, the sizes a backlogged mixer
/// hands the diarized path, must decode exactly like one frame per call:
/// same words, speakers and timestamps. Me talks first, then Them, each lane
/// silent while the other speaks.
#[test]
#[ignore = "loads the real Kyutai model; one Metal job at a time"]
fn dual_lane_chunking_matches_single_frame_pairs() {
    crate::debug::set_transcription_debug(false);
    let me_speech = sou_184_clip("ecorp-q4-close");
    let them_speech = sou_184_clip("ecorp-q4-intro");
    let total = me_speech.len() + them_speech.len();
    let mut me = me_speech.clone();
    me.resize(total, 0.0);
    let mut them = vec![0.0; me_speech.len()];
    them.extend_from_slice(&them_speech);
    let turn = me_speech.len() as f64 / SAMPLE_RATE as f64;
    let duration = total as f64 / SAMPLE_RATE as f64;

    let mut engine = KyutaiEngine::new();
    engine.load_model(&session_reset_model_dir()).unwrap();
    engine.set_diarization(true);
    let reference = dual_finals(&mut engine, &me, &them, 1);
    for speaker in [Speaker::Me, Speaker::Them] {
        let lane: Vec<_> = reference
            .iter()
            .filter(|segment| segment.speaker == Some(speaker))
            .collect();
        assert!(!lane.is_empty(), "{speaker:?} produced no final segment");
        assert!(
            lane.windows(2)
                .all(|pair| pair[1].start_time >= pair[0].start_time),
            "{speaker:?} start times must be monotone"
        );
        for segment in lane {
            let in_turn = match speaker {
                Speaker::Me => segment.start_time < turn,
                Speaker::Them => segment.start_time >= turn && segment.start_time <= duration,
            };
            assert!(
                in_turn,
                "{speaker:?} segment {:?} at {:.2} s is outside its turn (turn change at {turn:.2} s)",
                segment.text, segment.start_time
            );
        }
    }
    let refreshes = engine.model.as_ref().unwrap().refresh_count;
    println!(
        "1 frame per call: {} finals, {refreshes} refreshes over {duration:.1} s",
        reference.len()
    );

    for frames_per_call in [6, 7, 10] {
        let observed = dual_finals(&mut engine, &me, &them, frames_per_call);
        assert_eq!(
            observed.len(),
            reference.len(),
            "{frames_per_call} frames per call: final count differs"
        );
        for (index, (observed, expected)) in observed.iter().zip(&reference).enumerate() {
            assert!(
                observed.text == expected.text
                    && observed.speaker == expected.speaker
                    && (observed.start_time - expected.start_time).abs() < 1e-6
                    && (observed.end_time - expected.end_time).abs() < 1e-6,
                "{frames_per_call} frames per call: segment {index} {:?} {:?} {:.3}-{:.3}, \
                 one frame per call {:?} {:?} {:.3}-{:.3}",
                observed.text,
                observed.speaker,
                observed.start_time,
                observed.end_time,
                expected.text,
                expected.speaker,
                expected.start_time,
                expected.end_time
            );
        }
        println!(
            "{frames_per_call} frames per call: {} finals identical",
            observed.len()
        );
    }
    engine.unload_model().unwrap();
}
