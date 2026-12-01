//! The vendored contract is the arbiter: our wire output must validate against it, and its fixtures
//! must decode into our types. Expected values come from the vendored files, never from our code.
use adapters::control_http::{
    give_up_wire, heartbeat_wire, heartbeat_wire_input, heartbeat_wire_with, parse_reply, parse_session,
    programme_phase_wire,
};
use adapters::sponsor_line::{parse_sponsor_line, END_KEYS, SOURCE_WORDS, START_KEYS, STYLE_WORDS};
use app::ports::{FetchError, Measured, PictureSize, PlayoutTotals};
use domain::airings::{
    is_utc_instant, AiringBatch, AiringBuffer, AiringLine, AiringSource, AiringStyle, LineRefusal,
    AIRING_BREAK_KIND_MAX_UNITS, AIRING_BUFFER_CAP, AIRING_ID_MAX_UNITS,
};
use domain::cef_health::CefHealth;
use domain::config::{OutputProfile, Thresholds};
use domain::health::{
    BeatState, ExitDetail, ExitInfo, GraphicsStatus, HealthReport, LinkStatus, PhaseChannel,
};
use domain::input_link::{GiveUp, GiveUpReason};
use domain::ladder::Rung;
use domain::lifecycle::ExitReason;
use domain::output_link::Encoded;
use domain::programme::ProgrammePhase;
use domain::supervisor::{Desired, Effect, Event, Refusal, SignalKind, Supervisor};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `docs/_INDEX.md` Owed 24: web's own pin of `docs/contracts/relay-job.v1.json`, copied from
/// `seazn.club` `apps/web/src/server/api-v1/__tests__/relay-contract.test.ts` (`SHA256`, at
/// 4c9e29760c on web main: the airing's `style` `chip` and `source` `title` (web 337d8fb71e and
/// 4c5d7d772a, per-sport overlay T4), the camera's keys the heartbeat declares (T44: 740215c1af,
/// 5181d573e6, 1f53a91df3) and the `phoneLiveEdge` prose (a020b999ab); before it 61a8cdd935 on web
/// main, R4 PR A's merge: the heartbeat's `airings` and `airingsDropped`, S8 (first vendored at
/// fef4751faf on `feat/r4-sponsors`); before that 4a9e180958 on web main, web PR #1052's merge:
/// `output`'s description only, 1080p30 the default (owner ruling 2026-10-27, F-033); before that
/// 228a3b7057, web PR #1040's merge, the reply's `phoneLiveEdge`, Owed 108 fix (b); before that
/// dec7b95d9, the `restart` exit word, Owed 66). A contract bump moves web's constant and this one
/// together; a vendored file that hashes otherwise drifted from the contract web enforces.
const WEB_PINNED_CONTRACT_SHA256: &str = "09a00af20b1eda6d9ac1323e6ce086702da165ed28615501c87d8859573cd588";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts")
}
fn fixtures_dir() -> PathBuf {
    root().join("fixtures/relay-job.v1")
}
fn fixture(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixtures_dir().join(name)).expect(name)).expect("json")
}
fn contract() -> Value {
    serde_json::from_str(&std::fs::read_to_string(root().join("relay-job.v1.json")).unwrap()).unwrap()
}
fn schema_def(def: &str) -> jsonschema::Validator {
    let doc = contract();
    // A fresh wrapper, never a mutated copy of the doc: 2020-12 ANDs sibling keywords beside $ref,
    // so a root that carried its own schema would leak into every def's validation.
    let s = json!({ "$schema": doc["$schema"], "$defs": doc["$defs"], "$ref": format!("#/$defs/{def}") });
    jsonschema::validator_for(&s).expect("schema compiles")
}
fn violations(v: &jsonschema::Validator, wire: &Value) -> Vec<String> {
    v.iter_errors(wire).map(|e| e.to_string()).collect()
}
/// The heartbeat property's declared words (its `anyOf`'s string branch), from the vendored schema.
fn declared_words(key: &str) -> Vec<String> {
    let prop = &contract()["$defs"]["heartbeat"]["properties"][key];
    let branch = prop["anyOf"]
        .as_array()
        .and_then(|a| a.iter().find(|b| b["type"] == "string"))
        .unwrap_or(prop);
    let words: Vec<String> = branch["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("{key}: no enum in the contract"))
        .iter()
        .map(|w| w.as_str().unwrap().to_owned())
        .collect();
    assert!(!words.is_empty(), "{key}: empty enum");
    words
}

// ---- every variant, kept complete by exhaustive matches (a new variant fails to compile) ----

fn all_states() -> Vec<BeatState> {
    let all = vec![
        BeatState::Starting,
        BeatState::Playing,
        BeatState::Stalled,
        BeatState::Stopped,
    ];
    for s in &all {
        match s {
            BeatState::Starting | BeatState::Playing | BeatState::Stalled | BeatState::Stopped => {}
        }
    }
    all
}
fn all_phases() -> Vec<ProgrammePhase> {
    use ProgrammePhase::*;
    let all = vec![Waiting, Live, Frozen, Reconnecting, Final];
    for p in &all {
        match p {
            Waiting | Live | Frozen | Reconnecting | Final => {}
        }
    }
    all
}
fn all_links() -> Vec<LinkStatus> {
    let all = vec![LinkStatus::Connecting, LinkStatus::Connected, LinkStatus::Backoff];
    for l in &all {
        match l {
            LinkStatus::Connecting | LinkStatus::Connected | LinkStatus::Backoff => {}
        }
    }
    all
}
fn all_graphics() -> Vec<GraphicsStatus> {
    use GraphicsStatus::*;
    let all = vec![Starting, Ready, Restarting, Failed];
    for g in &all {
        match g {
            Starting | Ready | Restarting | Failed => {}
        }
    }
    all
}
fn all_rungs() -> Vec<Rung> {
    let all = vec![Rung::Full, Rung::OverlayHalfRate];
    for r in &all {
        match r {
            Rung::Full | Rung::OverlayHalfRate => {}
        }
    }
    all
}
fn all_channels() -> Vec<PhaseChannel> {
    let all = vec![PhaseChannel::Loopback, PhaseChannel::Web];
    for c in &all {
        match c {
            PhaseChannel::Loopback | PhaseChannel::Web => {}
        }
    }
    all
}

/// A plain report: every enum at its first variant, every counter 0, nothing optional set.
fn report() -> HealthReport {
    HealthReport {
        state: BeatState::Starting,
        programme_phase: ProgrammePhase::Waiting,
        input: LinkStatus::Connecting,
        output: LinkStatus::Connecting,
        graphics: GraphicsStatus::Starting,
        input_kicks: 0,
        input_kick_alert: false,
        pipeline_rebuilds: 0,
        sink_swaps: 0,
        dropped_frames: 0,
        rung: Rung::Full,
        score_stale: None,
        heartbeat_failures: 0,
        phase_channel: None,
        exit: None,
        input_give_up: None,
    }
}
fn stopped(reason: ExitReason, detail: Option<&str>) -> HealthReport {
    HealthReport {
        state: BeatState::Stopped,
        exit: Some(ExitInfo {
            reason,
            detail: detail.map(ExitDetail::new),
        }),
        ..report()
    }
}
fn full_measured() -> Measured {
    Measured {
        fps: Some(30.0),
        bitrate_kbps: Some(4_000),
        egress_bytes: Some(1_234_567),
        measured_latency_ms: Some(2_900),
        encoder_speed: Some(1.0),
        cpu_pct: Some(41.5),
        mem_mb: Some(812),
        camera_frames_replaced: Some(57),
        camera_playout: Some(PlayoutTotals {
            repeat_ticks: 11,
            audio_pad_bytes: 12_800,
            audio_overflow_bytes: 4,
            audio_late_bytes: 6_400,
            reanchors: 2,
        }),
        input_received_fps: Some(29.9),
        input_received_kbps: Some(3_500),
        input_withheld_spans: Some(4),
        input_queue_overruns: Some(2),
        // Task E: a camera's own size, not the 1280x720 programme's.
        input_picture: Some(PictureSize {
            width: 1_920,
            height: 1_080,
        }),
    }
}

// ---- the files ----

#[test]
fn vendored_files_match_their_pins() {
    let pins: Value =
        serde_json::from_str(&std::fs::read_to_string(root().join("VENDORED.json")).unwrap()).unwrap();
    let files = pins["files"].as_object().expect("files map");
    eprintln!("pinned files checked: {}", files.len());
    assert!(!files.is_empty(), "anti-vacuity: no pinned files");
    for (rel, want) in files {
        let got = hex::encode(Sha256::digest(std::fs::read(root().join(rel)).expect(rel)));
        assert_eq!(
            &got,
            want.as_str().unwrap(),
            "{rel} drifted from its pin — re-vendor, never hand-edit"
        );
    }
}

/// The pin map is the directory: no unpinned file sits beside the pinned ones, and the contract plus
/// every fixture is pinned (the script's "fixtures + 1").
#[test]
fn every_vendored_file_is_pinned_and_every_pin_names_one() {
    let pins: Value =
        serde_json::from_str(&std::fs::read_to_string(root().join("VENDORED.json")).unwrap()).unwrap();
    let pinned: Vec<String> = pins["files"].as_object().unwrap().keys().cloned().collect();
    let mut on_disk = Vec::new();
    let mut stack = vec![root()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            assert!(
                !meta.file_type().is_symlink(),
                "{}: a symlink in contracts/",
                p.display()
            );
            if meta.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(root())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel != "VENDORED.json" {
                    on_disk.push(rel);
                }
            }
        }
    }
    on_disk.sort();
    let mut sorted = pinned.clone();
    sorted.sort();
    eprintln!(
        "vendored files on disk: {}, pinned: {}",
        on_disk.len(),
        pinned.len()
    );
    assert!(
        on_disk.len() > 1,
        "anti-vacuity: the contract and at least one fixture"
    );
    assert_eq!(
        on_disk, sorted,
        "contracts/ and VENDORED.json disagree: re-vendor with the script"
    );
    let fixtures = std::fs::read_dir(fixtures_dir()).unwrap().count();
    assert_eq!(pinned.len(), fixtures + 1, "every fixture plus the contract");
    assert!(
        pinned.iter().any(|p| p == "relay-job.v1.json"),
        "the contract itself is pinned"
    );
}

/// Owed 24: the vendored contract is the one web pins, from a full web commit sha.
#[test]
fn the_vendored_contract_is_the_one_web_pins() {
    let got = hex::encode(Sha256::digest(
        std::fs::read(root().join("relay-job.v1.json")).unwrap(),
    ));
    assert_eq!(
        got, WEB_PINNED_CONTRACT_SHA256,
        "relay-job.v1.json is not the contract web pins"
    );
    let pins: Value =
        serde_json::from_str(&std::fs::read_to_string(root().join("VENDORED.json")).unwrap()).unwrap();
    assert_eq!(pins["source"], "seazn-club/seazn.club");
    let commit = pins["commit"].as_str().unwrap();
    assert!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "VENDORED.json must name a full commit sha, got {commit:?}"
    );
}

// ---- the wire words ----

/// Owed 24 (amended 2026-10-18): the contract's `rung` is exactly `full|overlay_half_rate`, and
/// every `Rung` writes one of them.
#[test]
fn the_rung_enum_is_exactly_full_and_overlay_half_rate() {
    assert_eq!(declared_words("rung"), ["full", "overlay_half_rate"]);
    let v = schema_def("heartbeat");
    let mut checked = 0;
    for r in all_rungs() {
        let wire = heartbeat_wire(&HealthReport { rung: r, ..report() }, &Measured::default());
        assert!(violations(&v, &wire).is_empty(), "{r:?}: {wire}");
        checked += 1;
    }
    eprintln!("rungs checked: {checked}");
    assert_eq!(checked, 2);
}

/// Each enum key's wire words, over every variant, are EXACTLY the contract's words for that key:
/// none outside it (web answers 400), and none of its words unreachable (a dropped mapping).
#[test]
fn every_wire_word_is_one_the_contract_declares_and_all_are_used() {
    let v = schema_def("heartbeat");
    let mut reports: Vec<(&str, HealthReport)> = Vec::new();
    for s in all_states() {
        let r = if s == BeatState::Stopped {
            stopped(ExitReason::Ended, None)
        } else {
            HealthReport { state: s, ..report() }
        };
        reports.push(("state", r));
    }
    for p in all_phases() {
        reports.push((
            "programmePhase",
            HealthReport {
                programme_phase: p,
                ..report()
            },
        ));
    }
    for l in all_links() {
        reports.push(("input", HealthReport { input: l, ..report() }));
        reports.push((
            "output",
            HealthReport {
                output: l,
                ..report()
            },
        ));
    }
    for g in all_graphics() {
        reports.push((
            "graphics",
            HealthReport {
                graphics: g,
                ..report()
            },
        ));
    }
    for r in all_rungs() {
        reports.push(("rung", HealthReport { rung: r, ..report() }));
    }
    for c in all_channels() {
        reports.push((
            "phaseChannel",
            HealthReport {
                phase_channel: Some(c),
                ..report()
            },
        ));
    }
    for r in ExitReason::ALL {
        reports.push(("exitReason", stopped(r, None)));
    }
    let mut seen: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (key, r) in &reports {
        let wire = heartbeat_wire(r, &Measured::default());
        let errs = violations(&v, &wire);
        assert!(errs.is_empty(), "{key}: {wire} violates the contract: {errs:?}");
        let word = wire[*key]
            .as_str()
            .unwrap_or_else(|| panic!("{key} absent in {wire}"));
        let declared = declared_words(key);
        assert!(
            declared.iter().any(|d| d == word),
            "{key}: {word:?} is not in {declared:?}"
        );
        let entry = seen.entry(key).or_default();
        if !entry.iter().any(|w| w == word) {
            entry.push(word.to_owned());
        }
    }
    for (key, mut words) in seen.clone() {
        let mut declared = declared_words(key);
        words.sort();
        declared.sort();
        assert_eq!(words, declared, "{key}: some declared word is never written");
    }
    eprintln!(
        "wire words checked: {} reports over {} keys",
        reports.len(),
        seen.len()
    );
    assert_eq!(seen.len(), 8, "anti-vacuity: every enum key");
}

/// C12's endpoint reuses this mapping: it must agree with the beat, word for word, and with the
/// contract's `phaseReply.phase` words.
#[test]
fn programme_phase_wire_is_the_beats_word() {
    let reply_words: Vec<String> = contract()["$defs"]["phaseReply"]["properties"]["phase"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap().to_owned())
        .collect();
    let mut checked = 0;
    for p in all_phases() {
        let wire = heartbeat_wire(
            &HealthReport {
                programme_phase: p,
                ..report()
            },
            &Measured::default(),
        );
        assert_eq!(wire["programmePhase"], programme_phase_wire(p), "{p:?}");
        assert!(
            reply_words.iter().any(|w| w == programme_phase_wire(p)),
            "{p:?} not a phaseReply word"
        );
        checked += 1;
    }
    eprintln!("phases checked: {checked}");
    assert_eq!(checked, reply_words.len(), "every phaseReply word, once");
}

// ---- absent is not zero ----

#[test]
fn unmeasured_values_are_absent_not_zero() {
    let t = Thresholds::default();
    let s = Supervisor::new(t).decide(Event::Tick, 0).next;
    let wire = heartbeat_wire(&s.health(0), &Measured::default());
    for k in [
        "fps",
        "bitrateKbps",
        "egressBytes",
        "measuredLatencyMs",
        "encoderSpeed",
        "cpuPct",
        "memMb",
        "scoreStale",
        "phaseChannel",
        "exitReason",
        "exitDetail",
    ] {
        assert!(
            wire.get(k).is_none(),
            "{k} must be omitted when unmeasured, got {:?}",
            wire.get(k)
        );
    }
}

/// A present 0 is a measured zero (contract README, "Absent is not zero"): it is sent, as 0.
#[test]
fn a_measured_zero_is_sent_as_zero() {
    let m = Measured {
        fps: Some(0.0),
        bitrate_kbps: Some(0),
        egress_bytes: Some(0),
        measured_latency_ms: Some(0),
        encoder_speed: Some(0.0),
        cpu_pct: Some(0.0),
        mem_mb: Some(0),
        // Measured, but not a contract key (Owed 90): `camera_frames_replaced_stays_off_the_wire…`.
        camera_frames_replaced: Some(0),
        // Measured, logs only (C4): `camera_playout_stays_off_the_wire`.
        camera_playout: Some(PlayoutTotals::default()),
        // Not on a default beat (C2, S4): `the_camera_keys_stay_off_a_default_beat…`.
        input_received_fps: Some(0.0),
        input_received_kbps: Some(0),
        input_withheld_spans: Some(0),
        input_queue_overruns: Some(0),
        // Not on a default beat either (Task E): `an_input_beat_carries_the_pictures_size_…`.
        input_picture: None,
    };
    let wire = heartbeat_wire(&report(), &m);
    let mut checked = 0;
    for k in [
        "fps",
        "bitrateKbps",
        "egressBytes",
        "measuredLatencyMs",
        "encoderSpeed",
        "cpuPct",
        "memMb",
    ] {
        assert_eq!(wire[k].as_f64(), Some(0.0), "{k}: {wire}");
        checked += 1;
    }
    // The domain's own counters are always present, 0 included.
    for k in ["inputKicks", "pipelineRebuilds", "sinkSwaps", "droppedFrames"] {
        assert_eq!(wire[k], 0, "{k}: {wire}");
        checked += 1;
    }
    assert_eq!(wire["inputKickAlert"], false);
    assert!(violations(&schema_def("heartbeat"), &wire).is_empty(), "{wire}");
    eprintln!("measured zeros checked: {checked}");
    assert_eq!(checked, 11);
}

/// Owed 81 (i), Owed 90: `camera_frames_replaced` is measured, but the vendored `heartbeat` declares
/// no key for it and refuses an unknown one (`additionalProperties: false`; web's `RelayHeartbeat` is
/// `.strict()`, so the beat would be a 400 and lost). The wire therefore never carries it, 0 and the
/// largest count included, and the beat is the same as without it. When a re-vendor brings the key
/// this test reds, and the field is wired then.
#[test]
fn camera_frames_replaced_stays_off_the_wire_until_the_contract_declares_it() {
    let hb = &contract()["$defs"]["heartbeat"];
    assert_eq!(
        hb["additionalProperties"], false,
        "the contract refuses an unknown key"
    );
    let declared = hb["properties"].as_object().expect("the heartbeat's properties");
    assert!(
        declared.get("cameraFramesReplaced").is_none(),
        "the contract declares cameraFramesReplaced now: write it on the wire (Owed 90)"
    );
    let v = schema_def("heartbeat");
    let without = heartbeat_wire(
        &report(),
        &Measured {
            camera_frames_replaced: None,
            ..full_measured()
        },
    );
    let mut checked = 0;
    for n in [0, 57, u64::MAX] {
        let m = Measured {
            camera_frames_replaced: Some(n),
            ..full_measured()
        };
        let wire = heartbeat_wire(&report(), &m);
        let keys = wire.as_object().expect("an object");
        assert!(
            keys.keys().all(|k| declared.contains_key(k)),
            "{n}: a key the contract does not declare: {wire}"
        );
        assert_eq!(wire, without, "{n}: the count changes nothing on the wire");
        assert!(violations(&v, &wire).is_empty(), "{wire}");
        checked += 1;
    }
    eprintln!("camera_frames_replaced counts kept off the wire: {checked}");
    assert_eq!(checked, 3);
}

/// C4 (Owed 89): the camera playout's counts are logs only (the brief: no wire field; a new beat
/// key needs web's task first, Owed 90). The contract declares none of them, and the beat is the
/// same with them as without, at 0, at a mid value and at the largest.
#[test]
fn camera_playout_stays_off_the_wire() {
    let hb = &contract()["$defs"]["heartbeat"];
    let declared = hb["properties"].as_object().expect("the heartbeat's properties");
    for key in [
        "repeatTicks",
        "cameraRepeatTicks",
        "audioPadBytes",
        "audioOverflowBytes",
    ] {
        assert!(declared.get(key).is_none(), "the contract declares {key} now");
    }
    let v = schema_def("heartbeat");
    let without = heartbeat_wire(
        &report(),
        &Measured {
            camera_playout: None,
            ..full_measured()
        },
    );
    let mut checked = 0;
    for n in [0, 6_400, u64::MAX] {
        let m = Measured {
            camera_playout: Some(PlayoutTotals {
                repeat_ticks: n,
                audio_pad_bytes: n,
                audio_overflow_bytes: n,
                audio_late_bytes: n,
                reanchors: n,
            }),
            ..full_measured()
        };
        let wire = heartbeat_wire(&report(), &m);
        assert_eq!(wire, without, "{n}: the playout changes nothing on the wire");
        assert!(violations(&v, &wire).is_empty(), "{wire}");
        checked += 1;
    }
    eprintln!("camera playout totals kept off the wire: {checked}");
    assert_eq!(checked, 3);
}

// ---- C2 (S4): the camera's keys, which web's T44 declares (vendored at 4c9e29760c) ----

/// The files that proposed the camera's keys for the contract, outside `contracts/` (never hand-edited):
/// C2's four and C3's two (`docs/specs/2026-11-24-heartbeat-input-keys.proposed.json`, web's T44 pinned
/// that file's bytes, so it stays as it was) and Task E's two (the picture size, its own file). They name
/// the keys the compositor writes; the vendored contract is what a beat validates against.
const PROPOSAL_FILES: [&str; 2] = [
    "2026-11-24-heartbeat-input-keys.proposed.json",
    "2026-11-26-heartbeat-input-picture.proposed.json",
];

/// One proposal file's keys.
fn proposed_keys_in(file: &str) -> serde_json::Map<String, Value> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/specs")
        .join(file);
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    doc["properties"]
        .as_object()
        .expect("the proposal's properties")
        .clone()
}

/// Every camera key proposed for the contract, the files' together (no key is in two of them).
fn proposed_input_keys() -> serde_json::Map<String, Value> {
    let mut all = serde_json::Map::new();
    for f in PROPOSAL_FILES {
        for (k, v) in proposed_keys_in(f) {
            assert!(all.insert(k.clone(), v).is_none(), "{k} is proposed twice");
        }
    }
    all
}

fn all_give_up_reasons() -> Vec<GiveUpReason> {
    use GiveUpReason::*;
    let all = vec![ConnectTimeout, Stalled, PhoneLiveDiscard, HoldEnd, Eos, Error];
    // A new reason is a compile error here, so it cannot be left out of the sweep.
    for r in &all {
        match r {
            ConnectTimeout | Stalled | PhoneLiveDiscard | HoldEnd | Eos | Error => {}
        }
    }
    all
}

/// C2 (S4): web's heartbeat is strict, and the vendored contract (4c9e29760c) declares all eight of the
/// camera's keys. A default beat (`RELAY_INPUT_BEAT` unset) carries none of them, whatever the report and
/// the measurements hold, and is the same beat as without them; an input beat carries every one; both
/// validate against the vendored heartbeat as it stands. The flag stays off by default only because a
/// host whose web predates T44 would refuse the keys with a 400: it is not a contract gap any more.
#[test]
fn the_camera_keys_are_declared_ride_an_input_beat_and_stay_off_a_default_one() {
    let v = schema_def("heartbeat");
    let without = heartbeat_wire(&report(), &Measured::default());
    let declared = contract()["$defs"]["heartbeat"]["properties"]
        .as_object()
        .expect("the heartbeat's properties")
        .clone();
    let proposed = proposed_input_keys();
    // C2's four, C3's two (S5: the loss totals) and Task E's two (the picture size).
    assert_eq!(proposed.len(), 8, "the proposals' keys: {:?}", proposed.keys());
    for k in proposed.keys() {
        assert!(
            declared.contains_key(k),
            "the vendored contract does not declare {k}: a beat that carries it is a 400"
        );
    }
    let mut checked = 0;
    for r in all_give_up_reasons() {
        let h = HealthReport {
            input_give_up: Some(GiveUp { gen: 7, reason: r }),
            ..report()
        };
        let m = Measured {
            input_received_fps: Some(30.0),
            input_received_kbps: Some(2_500),
            input_withheld_spans: Some(3),
            input_queue_overruns: Some(1),
            input_picture: Some(PictureSize {
                width: 1_920,
                height: 1_080,
            }),
            ..Measured::default()
        };
        let wire = heartbeat_wire(&h, &m);
        assert_eq!(
            wire, without,
            "{r:?}: the camera's keys change nothing on a default beat"
        );
        assert!(violations(&v, &wire).is_empty(), "{wire}");
        let on = heartbeat_wire_input(&h, &m);
        for k in proposed.keys() {
            assert!(on.get(k).is_some(), "{r:?}: {k} missing from an input beat: {on}");
        }
        assert!(
            violations(&v, &on).is_empty(),
            "{r:?}: the vendored contract refuses an input beat: {on}"
        );
        checked += 1;
    }
    eprintln!(
        "default and input beats checked against the camera's keys: {checked}; keys declared: {}",
        proposed.len()
    );
    assert_eq!(checked, 6);
}

/// C2 (S4): an input beat validates against the vendored contract, every give-up reason's word is one
/// the contract declares and every declared word is written, the give-up's two keys go together, and
/// each measurement is absent until measured and a present 0 is a measured zero. Each vendored
/// declaration is the proposal's the compositor was written against (the types, not the description),
/// or the compositor writes a shape web refuses.
#[test]
fn an_input_beat_writes_the_declared_keys_and_only_their_words() {
    let v = schema_def("heartbeat");
    let proposed = proposed_input_keys();
    let words: Vec<String> = proposed["inputGiveUpReason"]["anyOf"][0]["enum"]
        .as_array()
        .expect("the reason's enum")
        .iter()
        .map(|w| w.as_str().unwrap().to_owned())
        .collect();
    let mut written = std::collections::BTreeSet::new();
    let mut checked = 0;
    for r in all_give_up_reasons() {
        for gen in [1, 2, u64::MAX] {
            let h = HealthReport {
                input_give_up: Some(GiveUp { gen, reason: r }),
                ..report()
            };
            let wire = heartbeat_wire_input(&h, &full_measured());
            assert!(violations(&v, &wire).is_empty(), "{r:?} {gen}: {wire}");
            assert_eq!(wire["inputGiveUpReason"], give_up_wire(r));
            assert!(words.contains(&give_up_wire(r).to_owned()), "{r:?}");
            assert!(wire["inputGiveUpGen"].as_u64().is_some_and(|g| g >= 1));
            written.insert(give_up_wire(r).to_owned());
            checked += 1;
        }
    }
    assert_eq!(
        written.into_iter().collect::<Vec<_>>(),
        {
            let mut w = words.clone();
            w.sort();
            w
        },
        "every declared word is written"
    );
    // Nothing given up, nothing measured: no camera key at all.
    let none = heartbeat_wire_input(&report(), &Measured::default());
    for k in proposed.keys() {
        assert!(none.get(k).is_none(), "{k} before it is known: {none}");
    }
    assert!(violations(&v, &none).is_empty(), "{none}");
    // A measured zero is sent as 0; a NaN or a negative rate is no measurement.
    let zero = heartbeat_wire_input(
        &report(),
        &Measured {
            input_received_fps: Some(0.0),
            input_received_kbps: Some(0),
            input_withheld_spans: Some(0),
            input_queue_overruns: Some(0),
            ..Measured::default()
        },
    );
    assert_eq!(zero["inputReceivedFps"].as_f64(), Some(0.0));
    assert_eq!(zero["inputReceivedKbps"], 0);
    // C3 (S5): the loss totals, a measured zero as 0.
    assert_eq!(zero["inputWithheldSpans"], 0);
    assert_eq!(zero["inputQueueOverruns"], 0);
    let bad = heartbeat_wire_input(
        &report(),
        &Measured {
            input_received_fps: Some(f64::NAN),
            ..Measured::default()
        },
    );
    assert!(bad.get("inputReceivedFps").is_none(), "{bad}");
    checked += 3;
    // The contract's declarations are the proposal's, every key (none is left undeclared).
    let declared = contract()["$defs"]["heartbeat"]["properties"].clone();
    let mut shapes = 0;
    for (k, want) in &proposed {
        let got = declared
            .get(k)
            .unwrap_or_else(|| panic!("{k}: the vendored contract does not declare it"));
        assert_eq!(
            got["anyOf"], want["anyOf"],
            "{k}: the vendored shape is not the proposal's"
        );
        shapes += 1;
    }
    eprintln!("input beats checked: {checked}; shapes matched: {shapes}");
    assert_eq!(checked, 6 * 3 + 3);
    assert_eq!(shapes, 8, "C2's four, C3's two and Task E's two");
}

/// Task E: the camera's picture size on an input beat. Both sides ride together as whole numbers
/// inside the proposal's own bounds (read from the proposal, never typed here), nothing rides with no
/// size known, a default beat (`RELAY_INPUT_BEAT` unset) never carries either whatever the sampler
/// holds, and a size outside the bounds is dropped as a PAIR (a 400 would lose the whole beat). The
/// sizes are a phone's own, in both orientations, and none is the 1280x720 programme. Every beat
/// validates against the vendored heartbeat.
#[test]
fn an_input_beat_carries_the_pictures_size_as_a_pair_inside_the_proposals_bounds() {
    let v = schema_def("heartbeat");
    let proposal = proposed_keys_in("2026-11-26-heartbeat-input-picture.proposed.json");
    assert_eq!(
        proposal.keys().cloned().collect::<Vec<_>>(),
        ["inputHeight", "inputWidth"],
        "the file declares the two keys, nothing else"
    );
    let bound = |key: &str, which: &str| proposal[key]["anyOf"][0][which].as_u64().expect(which) as u32;
    let (min, max) = (bound("inputWidth", "minimum"), bound("inputWidth", "maximum"));
    assert_eq!(
        (bound("inputHeight", "minimum"), bound("inputHeight", "maximum")),
        (min, max),
        "the two sides share their bounds"
    );
    assert!(
        min >= 1 && max > min,
        "premise: the proposal's bounds {min}..{max}"
    );
    let beat = |size: Option<PictureSize>| {
        heartbeat_wire_input(
            &report(),
            &Measured {
                input_picture: size,
                ..Measured::default()
            },
        )
    };
    let size = |width, height| Some(PictureSize { width, height });
    let mut checked = 0;
    // In bounds: each side its own, the pair validates against the vendored contract.
    for (w, h) in [
        (1_920, 1_080),
        (720, 1_280),
        (640, 360),
        (min, min),
        (max, max),
        (max, min),
        (min, max),
    ] {
        let wire = beat(size(w, h));
        assert_eq!(wire["inputWidth"], w, "{w}x{h}: {wire}");
        assert_eq!(wire["inputHeight"], h, "{w}x{h}: {wire}");
        assert!(violations(&v, &wire).is_empty(), "{w}x{h}: {wire}");
        checked += 1;
    }
    // No size known: neither key, and the beat validates.
    let none = beat(None);
    assert!(
        none.get("inputWidth").is_none() && none.get("inputHeight").is_none(),
        "{none}"
    );
    assert!(violations(&v, &none).is_empty(), "{none}");
    checked += 1;
    // Outside the bounds: dropped as a pair, whichever side is out, and the beat still validates.
    for (w, h) in [
        (0, 720),
        (1_280, 0),
        (0, 0),
        (max + 1, 720),
        (1_280, max + 1),
        (u32::MAX, u32::MAX),
    ] {
        let wire = beat(size(w, h));
        assert!(
            wire.get("inputWidth").is_none() && wire.get("inputHeight").is_none(),
            "{w}x{h} is outside {min}..{max}: {wire}"
        );
        assert!(violations(&v, &wire).is_empty(), "{w}x{h}: {wire}");
        checked += 1;
    }
    // A default beat never carries them, whatever the sampler holds, and validates against the
    // vendored contract as it stands.
    let default = heartbeat_wire(
        &report(),
        &Measured {
            input_picture: size(1_920, 1_080),
            ..Measured::default()
        },
    );
    assert!(
        default.get("inputWidth").is_none() && default.get("inputHeight").is_none(),
        "{default}"
    );
    assert!(violations(&v, &default).is_empty(), "{default}");
    checked += 1;
    eprintln!("picture beats checked: {checked}");
    assert_eq!(checked, 7 + 1 + 6 + 1);
}

/// "Never inserts a key whose value is unknown": a NaN or an infinity is not a measurement (JSON has
/// no such number, and serde writes `null`), and a negative one is outside the contract (`minimum:
/// 0`, a 400 that would lose the beat). All are omitted, and the beat still validates.
#[test]
fn a_non_finite_or_negative_measurement_is_omitted() {
    let v = schema_def("heartbeat");
    let mut checked = 0;
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, -0.5] {
        let m = Measured {
            fps: Some(bad),
            encoder_speed: Some(bad),
            cpu_pct: Some(bad),
            ..full_measured()
        };
        let wire = heartbeat_wire(&report(), &m);
        for k in ["fps", "encoderSpeed", "cpuPct"] {
            assert!(wire.get(k).is_none(), "{k} = {bad} must be omitted, got {wire}");
            checked += 1;
        }
        assert_eq!(wire["memMb"], 812, "the valid ones stay");
        assert!(violations(&v, &wire).is_empty(), "{wire}");
    }
    eprintln!("bad measurements checked: {checked}");
    assert_eq!(checked, 15);
}

/// Owed 86: the beat's `fps` is the real output rate, a measured f64, and is sent to one decimal (the
/// coordinator's decision, 2026-10-24, on the PR #69 review's I2: R1's chip printed the raw value,
/// "29.998128116638 fps"). Each case's wire value is that rule worked by hand; the other measured
/// floats are untouched, a negative rate stays omitted, and each beat validates.
#[test]
fn the_beats_fps_is_sent_to_one_decimal() {
    let v = schema_def("heartbeat");
    let mut checked = 0;
    for (fps, want, text) in [
        (29.998128116638, 30.0, "30.0"),
        (30.0, 30.0, "30.0"),
        (11.46, 11.5, "11.5"),
        (11.5, 11.5, "11.5"),
        (24.66, 24.7, "24.7"),
        (28.449, 28.4, "28.4"),
        (59.774, 59.8, "59.8"),
        (4.591, 4.6, "4.6"),
        (0.04, 0.0, "0.0"),
        (0.0, 0.0, "0.0"),
    ] {
        let m = Measured {
            fps: Some(fps),
            encoder_speed: Some(0.987_654),
            cpu_pct: Some(41.234_5),
            ..full_measured()
        };
        let wire = heartbeat_wire(&report(), &m);
        assert_eq!(wire["fps"].as_f64(), Some(want), "{fps}: {wire}");
        assert_eq!(wire["fps"].to_string(), text, "{fps}: {wire}");
        assert_eq!(wire["encoderSpeed"].as_f64(), Some(0.987_654), "{wire}");
        assert_eq!(wire["cpuPct"].as_f64(), Some(41.234_5), "{wire}");
        assert!(violations(&v, &wire).is_empty(), "{wire}");
        checked += 1;
    }
    let m = Measured {
        fps: Some(-0.04),
        ..full_measured()
    };
    assert!(
        heartbeat_wire(&report(), &m).get("fps").is_none(),
        "a negative rate is omitted"
    );
    checked += 1;
    eprintln!("fps values checked on the wire: {checked}");
    assert_eq!(checked, 11);
}

/// Every integer the contract declares has `maximum` 2^53 − 1 (a JSON number web reads exactly). A
/// counter past it is written at it, never above (a 400 would lose every later beat).
#[test]
fn integers_never_exceed_the_contracts_maximum() {
    let v = schema_def("heartbeat");
    let props = &contract()["$defs"]["heartbeat"]["properties"];
    let max = props["egressBytes"]["maximum"]
        .as_u64()
        .expect("the contract's integer maximum");
    let big = HealthReport {
        pipeline_rebuilds: u64::MAX,
        sink_swaps: u64::MAX,
        dropped_frames: u64::MAX,
        input_kicks: u32::MAX,
        ..report()
    };
    let m = Measured {
        egress_bytes: Some(u64::MAX),
        measured_latency_ms: Some(u64::MAX),
        mem_mb: Some(u64::MAX),
        ..Measured::default()
    };
    let wire = heartbeat_wire(&big, &m);
    let errs = violations(&v, &wire);
    assert!(errs.is_empty(), "{wire}: {errs:?}");
    let mut checked = 0;
    for k in [
        "pipelineRebuilds",
        "sinkSwaps",
        "droppedFrames",
        "egressBytes",
        "measuredLatencyMs",
    ] {
        assert_eq!(wire[k].as_u64(), Some(max), "{k}: {wire}");
        checked += 1;
    }
    assert_eq!(
        wire["inputKicks"].as_u64(),
        Some(u64::from(u32::MAX)),
        "a u32 fits as it is"
    );
    eprintln!("integers checked at the maximum: {checked}");
    assert_eq!(checked, 5);
}

// ---- the final beat's two keys ----

#[test]
fn non_final_beats_have_no_exit_keys() {
    let v = schema_def("heartbeat");
    let mut checked = 0;
    for s in all_states().into_iter().filter(|s| *s != BeatState::Stopped) {
        // With no exit, and with one the domain never pairs with this state: the contract's if/then
        // refuses exit keys off a `stopped` beat (a 400), so the state decides, not the field.
        let stray = ExitInfo {
            reason: ExitReason::Fatal,
            detail: Some("x".into()),
        };
        for exit in [None, Some(stray)] {
            let wire = heartbeat_wire(
                &HealthReport {
                    state: s,
                    exit,
                    ..report()
                },
                &full_measured(),
            );
            assert!(wire.get("exitReason").is_none(), "{s:?}: {wire}");
            assert!(wire.get("exitDetail").is_none(), "{s:?}: {wire}");
            assert!(violations(&v, &wire).is_empty(), "{wire}");
            checked += 1;
        }
    }
    eprintln!("non-final beats checked: {checked}");
    assert_eq!(checked, 6);
}

/// Owed 27 (option a): an empty detail is absent, never "" (and so is a `None`).
#[test]
fn an_empty_detail_is_absent() {
    let v = schema_def("heartbeat");
    for detail in [Some(""), None] {
        let wire = heartbeat_wire(&stopped(ExitReason::Fatal, detail), &Measured::default());
        assert_eq!(wire["exitReason"], "fatal", "{detail:?}: {wire}");
        assert!(wire.get("exitDetail").is_none(), "{detail:?}: {wire}");
        assert!(violations(&v, &wire).is_empty(), "{wire}");
    }
    // And the domain's own beat: Event::Fatal { detail: Some("") } from a real supervisor.
    let s = booted(0, u64::MAX / 2);
    let d = s.decide(
        Event::Fatal {
            detail: Some(ExitDetail::new("")),
        },
        10,
    );
    let beats = beats_of(&d.effects);
    assert_eq!(beats.len(), 1, "the fatal exit's one beat");
    let wire = heartbeat_wire(beats[0], &Measured::default());
    assert_eq!(wire["exitReason"], "fatal");
    assert!(wire.get("exitDetail").is_none(), "{wire}");
}

/// A key in a URL near the front is redacted (without `redact` it would sit inside the first 100
/// characters), and a 500-character text, half emoji, is cut at 100 Unicode scalar values: exactly the
/// first 100 of the input. Both come from a real supervisor's fatal beat.
#[test]
fn exit_detail_is_redacted_and_capped() {
    let v = schema_def("heartbeat");
    let filler: String = (0..250).map(|i| if i % 2 == 0 { "😀x" } else { "é🎥" }).collect();
    assert_eq!(filler.chars().count(), 500, "test setup: 500 chars, half emoji");
    let key = "PLANTED-INPUT-B-KEY-1f2e";
    let token = "PLANTED-PAGE-TOKEN-9a8b";
    let pass = "PLANTED-SRT-PASS-3c4d";
    let cases = [
        (
            format!("push failed: rtmps://live.cloudflare.com:443/live2/{key} {filler}"),
            None,
        ),
        (
            format!("page https://seazn.club/overlay/fixtures/f?sid=s&st={token}&delay=3100 {filler}"),
            None,
        ),
        (format!("srtsrc: passphrase={pass} {filler}"), None),
        (
            format!("{filler} rtmps://live.cloudflare.com:443/live/{key}"),
            Some(100),
        ),
    ];
    let mut checked = 0;
    for (detail, exact) in cases {
        let s = booted(0, u64::MAX / 2);
        let d = s.decide(
            Event::Fatal {
                detail: Some(ExitDetail::new(detail.clone())),
            },
            10,
        );
        let beats = beats_of(&d.effects);
        assert_eq!(beats.len(), 1);
        assert_eq!(
            beats[0]
                .exit
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .map(ExitDetail::as_str),
            Some(detail.as_str()),
            "domain: verbatim"
        );
        let wire = heartbeat_wire(beats[0], &Measured::default());
        let got = wire["exitDetail"].as_str().expect("a non-empty detail is sent");
        for secret in [key, token, pass] {
            assert!(!got.contains(secret), "{secret} leaked: {got}");
        }
        assert!(got.chars().count() <= 100, "{} chars", got.chars().count());
        assert!(got.encode_utf16().count() <= 200, "web's zod bound");
        if let Some(n) = exact {
            assert_eq!(
                got.chars().count(),
                n,
                "cut at scalars, not bytes or UTF-16 units"
            );
            assert_eq!(
                got,
                detail.chars().take(n).collect::<String>(),
                "the first 100 scalars"
            );
        }
        assert!(violations(&v, &wire).is_empty(), "{wire}");
        checked += 1;
    }
    eprintln!("exit details checked: {checked}");
    assert_eq!(checked, 4);
}

// ---- the session ----

#[test]
fn composed_fixtures_decode_and_passthrough_is_refused() {
    let mut checked = 0;
    for (name, profile) in [
        ("session-composed-720p.json", OutputProfile::P720),
        ("session-composed-1080p.json", OutputProfile::P1080),
    ] {
        let f = fixture(name);
        let cfg = parse_session(&f).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let want = &f["output"];
        assert_eq!(u64::from(cfg.output.width), want["width"].as_u64().unwrap());
        assert_eq!(cfg.output, profile);
        assert_eq!(cfg.overlay_url, f["overlayUrl"].as_str().unwrap());
        assert_eq!(cfg.session_id, f["sessionId"].as_str().unwrap());
        assert_eq!(cfg.fixture_id.as_deref(), f["fixtureId"].as_str());
        assert_eq!(cfg.input.url, f["input"]["url"].as_str().unwrap());
        assert_eq!(cfg.input.stream_id, f["input"]["streamId"].as_str().unwrap());
        assert_eq!(cfg.input.passphrase, f["input"]["passphrase"].as_str().unwrap());
        assert_eq!(cfg.target.url, f["target"]["url"].as_str().unwrap());
        assert_eq!(cfg.target.stream_key, f["target"]["streamKey"].as_str().unwrap());
        assert_eq!(
            cfg.heartbeat_interval_ms,
            f["heartbeatIntervalMs"].as_u64().unwrap()
        );
        assert_eq!(cfg.overlay_delay_ms, f["overlayDelayMs"].as_u64().unwrap());
        checked += 1;
    }
    assert_eq!(
        parse_session(&fixture("session-passthrough.json")),
        Err(FetchError::Refused(Refusal::WrongMode))
    );
    eprintln!("composed fixtures decoded: {checked}");
    assert_eq!(checked, 2);
}

/// The fixture names are the contract's verdicts (fixtures README, "Names"): a plain `session-` vector
/// decodes, and every `refused-` and `invalid-` one is refused, as is the passthrough.
#[test]
fn every_session_fixture_gets_the_verdict_its_name_declares() {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for e in std::fs::read_dir(fixtures_dir()).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("session-") else {
            continue;
        };
        let got = parse_session(&fixture(&name));
        let verdict =
            if rest.starts_with("refused-") || rest.starts_with("invalid-") || rest == "passthrough.json" {
                assert_eq!(got, Err(FetchError::Refused(Refusal::WrongMode)), "{name}");
                "refused"
            } else {
                assert!(got.is_ok(), "{name}: {got:?}");
                "decoded"
            };
        *counts.entry(verdict).or_default() += 1;
    }
    eprintln!("session fixtures checked: {counts:?}");
    assert!(
        counts.get("decoded").copied().unwrap_or(0) >= 2,
        "anti-vacuity: {counts:?}"
    );
    assert!(
        counts.get("refused").copied().unwrap_or(0) >= 4,
        "anti-vacuity: {counts:?}"
    );
}

/// The reply vectors' verdicts (Owed 108 fix (b)): the contract admits every plain `reply-` vector
/// and refuses every `reply-invalid-` one, and the parser reads each one's `desiredState`, with the
/// `phoneLiveEdge` the vector carries when the contract admits it, and none when it refuses it (a bad
/// counter never costs the beat).
#[test]
fn every_reply_fixture_gets_the_verdict_its_name_declares() {
    let v = schema_def("heartbeatReply");
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for e in std::fs::read_dir(fixtures_dir()).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("reply-") else {
            continue;
        };
        let data = fixture(&name);
        let got = parse_reply(&data).unwrap_or_else(|| panic!("{name}: not read"));
        assert_eq!(
            Some(match got.desired {
                Desired::Live => "live",
                Desired::Ending => "ending",
            }),
            data["desiredState"].as_str(),
            "{name}"
        );
        let verdict = if rest.starts_with("invalid-") {
            assert!(
                !violations(&v, &data).is_empty(),
                "{name}: the contract admits it"
            );
            assert_eq!(got.phone_live_edge, None, "{name}");
            "refused"
        } else {
            assert_eq!(violations(&v, &data), Vec::<String>::new(), "{name}");
            assert_eq!(got.phone_live_edge, data["phoneLiveEdge"].as_u64(), "{name}");
            if got.phone_live_edge.is_some() {
                *counts.entry("with a counter").or_default() += 1;
            }
            "admitted"
        };
        *counts.entry(verdict).or_default() += 1;
    }
    eprintln!("reply fixtures checked: {counts:?}");
    for (verdict, floor) in [("admitted", 5), ("refused", 2), ("with a counter", 2)] {
        assert!(
            counts.get(verdict).copied().unwrap_or(0) >= floor,
            "anti-vacuity: {verdict}: {counts:?}"
        );
    }
}

/// The counter's bounds are the contract's (`heartbeatReply.phoneLiveEdge`'s integer branch): its
/// `minimum` and `maximum` read as themselves, and one past either reads as no counter, as does a
/// number past the maximum written with a fraction of zero.
#[test]
fn the_phone_live_counter_is_read_within_the_contracts_bounds() {
    let branches = contract()["$defs"]["heartbeatReply"]["properties"]["phoneLiveEdge"]["anyOf"].clone();
    let int = branches
        .as_array()
        .and_then(|a| a.iter().find(|b| b["type"] == "integer"))
        .expect("an integer branch")
        .clone();
    let (min, max) = (int["minimum"].as_u64().unwrap(), int["maximum"].as_u64().unwrap());
    let v = schema_def("heartbeatReply");
    let mut checked = 0;
    for (edge, want) in [
        (json!(min), Some(min)),
        (json!(max), Some(max)),
        (json!(max + 1), None),
        (json!(max as f64 * 2.0), None),
        (json!(min as i64 - 1), None),
    ] {
        let data = json!({ "desiredState": "live", "phoneLiveEdge": edge });
        assert_eq!(violations(&v, &data).is_empty(), want.is_some(), "{data}");
        let got = parse_reply(&data).expect("the reply is read");
        assert_eq!(got.phone_live_edge, want, "{data}");
        checked += 1;
    }
    eprintln!("bounds checked: {checked}");
    assert_eq!(checked, 5);
}

#[test]
fn overlay_delay_must_agree_with_the_overlay_url() {
    let mut odd = fixture("session-composed-720p.json");
    let delay = odd["overlayDelayMs"].as_u64().unwrap();
    odd["overlayDelayMs"] = json!(delay + 1);
    assert_eq!(
        parse_session(&odd),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "two disagreeing delays: refuse, never pick one"
    );
    let mut bare = fixture("session-composed-720p.json");
    let url = bare["overlayUrl"].as_str().unwrap().to_owned();
    let stripped = url
        .split('&')
        .filter(|kv| !kv.starts_with("delay=") && !kv.contains("?delay="))
        .collect::<Vec<_>>()
        .join("&");
    assert!(
        !stripped.contains("delay="),
        "test setup: delay= must be gone from {stripped}"
    );
    bare["overlayUrl"] = json!(stripped);
    assert_eq!(
        parse_session(&bare),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "an absent delay= is refused, never read as 0"
    );
    // The contract's prose: `delay=` appears exactly once.
    let mut twice = fixture("session-composed-720p.json");
    twice["overlayUrl"] = json!(format!("{url}&delay={delay}"));
    assert_eq!(
        parse_session(&twice),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "delay= twice"
    );
    let mut no_ms = fixture("session-composed-720p.json");
    no_ms.as_object_mut().unwrap().remove("overlayDelayMs");
    assert_eq!(
        parse_session(&no_ms),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "no overlayDelayMs"
    );
    // A delay of 0 is a real value (the contract: "0 is a real value, never unset").
    let mut zero = fixture("session-composed-720p.json");
    zero["overlayDelayMs"] = json!(0);
    zero["overlayUrl"] = json!(url.replace(&format!("delay={delay}"), "delay=0"));
    assert_eq!(parse_session(&zero).map(|c| c.overlay_delay_ms), Ok(0));
}

#[test]
fn output_must_be_a_declared_profile() {
    assert_eq!(
        parse_session(&fixture("session-composed-720p.json"))
            .unwrap()
            .output,
        OutputProfile::P720
    );
    assert_eq!(
        parse_session(&fixture("session-composed-1080p.json"))
            .unwrap()
            .output,
        OutputProfile::P1080
    );
    let mut checked = 0;
    for (field, value) in [
        ("width", 1000),
        ("height", 1000),
        ("fps", 60),
        ("videoKbps", 4001),
    ] {
        let mut odd = fixture("session-composed-720p.json");
        odd["output"][field] = json!(value);
        assert_eq!(
            parse_session(&odd),
            Err(FetchError::Refused(Refusal::WrongMode)),
            "{field} = {value}: an undeclared profile is refused, never improvised"
        );
        checked += 1;
    }
    eprintln!("odd profiles checked: {checked}");
    assert_eq!(checked, 4);
}

/// The four composed-only keys (contract `session` description): any one absent is refused, as is a
/// 0 heartbeat interval (`exclusiveMinimum: 0`), an input that is not SRT, and a session that is not
/// an object at all.
#[test]
fn a_composed_session_missing_a_composed_key_is_refused() {
    let mut checked = 0;
    for key in [
        "input",
        "output",
        "overlayUrl",
        "heartbeatIntervalMs",
        "target",
        "sessionId",
        "mode",
    ] {
        let mut odd = fixture("session-composed-720p.json");
        odd.as_object_mut().unwrap().remove(key);
        assert_eq!(
            parse_session(&odd),
            Err(FetchError::Refused(Refusal::WrongMode)),
            "{key} absent"
        );
        checked += 1;
    }
    let mut zero = fixture("session-composed-720p.json");
    zero["heartbeatIntervalMs"] = json!(0);
    assert_eq!(
        parse_session(&zero),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "a 0 interval"
    );
    let mut rtmp = fixture("session-composed-720p.json");
    rtmp["input"]["protocol"] = json!("rtmp");
    assert_eq!(
        parse_session(&rtmp),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "not srt"
    );
    // The contract's pattern `^srt://[^\s/?#@]+:\d+$`: a path, a query, userinfo, a space, no port.
    for url in [
        "srt://live.cloudflare.com:778/x",
        "srt://live.cloudflare.com:778?streamid=x",
        "srt://user@live.cloudflare.com:778",
        "srt://live.cloudflare.com/x:778",
        "srt://live cloudflare.com:778",
        "srt://live.cloudflare.com#x:778",
        "srt://live.cloudflare.com",
        "srt://:778",
        "srt://live.cloudflare.com:",
        "rtmps://live.cloudflare.com:778",
    ] {
        let mut odd = fixture("session-composed-720p.json");
        odd["input"]["url"] = json!(url);
        assert_eq!(
            parse_session(&odd),
            Err(FetchError::Refused(Refusal::WrongMode)),
            "{url}"
        );
        checked += 1;
    }
    // A composed body whose mode says otherwise: every composed key is there, and still refused.
    let mut passthrough = fixture("session-composed-720p.json");
    passthrough["mode"] = json!("passthrough");
    assert_eq!(
        parse_session(&passthrough),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "mode passthrough with every composed key"
    );
    for odd in [json!(null), json!([]), json!("composed"), json!({})] {
        assert_eq!(
            parse_session(&odd),
            Err(FetchError::Refused(Refusal::WrongMode)),
            "{odd}"
        );
        checked += 1;
    }
    eprintln!("refused shapes checked: {}", checked + 3);
    assert_eq!(checked, 21);
}

/// F-006: `fixtureId` is nullable (the session outlives its fixture), and a null decodes as `None`.
#[test]
fn a_null_fixture_id_decodes_as_none() {
    let mut f = fixture("session-composed-720p.json");
    f["fixtureId"] = Value::Null;
    assert_eq!(parse_session(&f).map(|c| c.fixture_id), Ok(None));
    let mut n = fixture("session-composed-720p.json");
    n["fixtureId"] = json!(7);
    assert_eq!(
        parse_session(&n),
        Err(FetchError::Refused(Refusal::WrongMode)),
        "neither a string nor null"
    );
}

/// AGENTS.md §7: a decoded session's `Debug` carries none of its four credentials.
#[test]
fn a_decoded_session_never_prints_its_credentials() {
    let mut checked = 0;
    for name in ["session-composed-720p.json", "session-composed-1080p.json"] {
        let f = fixture(name);
        let dbg = format!("{:?}", parse_session(&f).unwrap());
        for secret in [
            f["target"]["streamKey"].as_str().unwrap(),
            f["input"]["streamId"].as_str().unwrap(),
            f["input"]["passphrase"].as_str().unwrap(),
            f["pageToken"].as_str().unwrap(),
        ] {
            assert!(!dbg.contains(secret), "{name}: {secret} in {dbg}");
            checked += 1;
        }
        assert!(
            dbg.contains(f["sessionId"].as_str().unwrap()),
            "the session id is not a secret: {dbg}"
        );
    }
    eprintln!("credentials checked: {checked}");
    assert_eq!(checked, 8);
}

// ---- every beat a real supervisor emits ----

/// One supervisor and a fake world around it, on C08's 33 ms tick: it answers every effect the way the
/// adapters will (a rebuilt input connects, a new sink sends bytes, a restarted page gets ready and
/// beats, a drain finishes) and records every beat.
struct World {
    s: Supervisor,
    now: u64,
    camera: bool,
    pending: Vec<Event>,
    sink_gen: u64,
    sink_total: u64,
    page_gen: u64,
    last_progress: u64,
    last_alive: u64,
    progress_sent: usize,
    swaps: Vec<u64>,
    beats: Vec<HealthReport>,
    exit: Option<i32>,
}

const TICK: u64 = 33;
/// One second of 720p video at its declared bitrate, in bytes: the growth of the sink's total per
/// progress report (Owed 13: a growing `out-bytes-total`).
fn bytes_per_second() -> u64 {
    u64::from(OutputProfile::P720.video_kbps) * 1_000 / 8
}

impl World {
    fn new() -> Self {
        Self {
            s: Supervisor::new(Thresholds::default()),
            now: 0,
            camera: true,
            pending: Vec::new(),
            sink_gen: 0,
            sink_total: 0,
            page_gen: 0,
            last_progress: 0,
            last_alive: 0,
            progress_sent: 0,
            swaps: Vec::new(),
            beats: Vec::new(),
            exit: None,
        }
    }

    fn decide(&mut self, ev: Event) {
        if self.exit.is_some() {
            return;
        }
        let d = self.s.decide(ev, self.now);
        for e in d.effects {
            match e {
                Effect::RebuildInput { gen } => self.pending.push(Event::InputConnected { gen }),
                Effect::SwapSink { gen, .. } => {
                    self.swaps.push(gen);
                    self.sink_gen = gen;
                    self.sink_total = 0;
                }
                Effect::RestartGraphics { gen }
                | Effect::ReloadGraphics { gen, .. }
                | Effect::ReloadGraphicsNoFrames { gen, .. } => {
                    self.page_gen = gen;
                    // Ready, its latest frame written at the ready and reported (C11, Owed 99).
                    self.pending.push(Event::CefReady { gen });
                    self.pending.push(Event::CefPainted { gen });
                }
                Effect::DrainOutput => self.pending.push(Event::OutputDrained),
                Effect::SendHeartbeat(h) => self.beats.push(h),
                Effect::Exit(c) => self.exit = Some(c),
                // The input connects at once here, so no generation is given up (C10b), and none is
                // taken back (C3).
                Effect::AbandonInput { .. }
                | Effect::TakeBackInput { .. }
                | Effect::FetchSession
                | Effect::StartProgramme
                | Effect::HideOverlay { .. }
                | Effect::StepDown(_) => {}
            }
        }
        self.s = d.next;
    }

    fn boot(&mut self, heartbeat_interval_ms: u64, deadline_at: u64) {
        self.decide(Event::Tick);
        self.decide(Event::BootstrapOk {
            heartbeat_interval_ms,
            deadline_at,
        });
    }

    /// Advance to `until` on the tick, feeding frames while the camera is on, a growing byte total
    /// and a page beat every second, and every queued reply.
    fn run_until(&mut self, until: u64) {
        while self.now < until && self.exit.is_none() {
            self.now += TICK;
            for ev in std::mem::take(&mut self.pending) {
                self.decide(ev);
            }
            if self.camera {
                self.decide(Event::InputFrame {
                    gen: self.s.input_generation(),
                });
            }
            if self.sink_gen > 0 && self.now - self.last_progress >= 1_000 {
                self.sink_total += bytes_per_second();
                self.last_progress = self.now;
                self.progress_sent += 1;
                self.decide(Event::OutputProgress {
                    gen: self.sink_gen,
                    total_bytes: self.sink_total,
                    encoded: Encoded::default(),
                });
            }
            if self.page_gen > 0 && self.now - self.last_alive >= 1_000 {
                self.last_alive = self.now;
                self.decide(Event::CefAlive { gen: self.page_gen });
            }
            self.decide(Event::Tick);
        }
    }
}

fn booted(now: u64, deadline_at: u64) -> Supervisor {
    let s = Supervisor::new(Thresholds::default()).decide(Event::Tick, 0).next;
    s.decide(
        Event::BootstrapOk {
            heartbeat_interval_ms: Thresholds::default().heartbeat_interval_ms,
            deadline_at,
        },
        now,
    )
    .next
}

fn beats_of(fx: &[Effect]) -> Vec<&HealthReport> {
    fx.iter()
        .filter_map(|e| {
            if let Effect::SendHeartbeat(h) = e {
                Some(h)
            } else {
                None
            }
        })
        .collect()
}

/// The fatal text the sweep's fatal sessions carry: a key in a URL and 500 characters (Owed 27).
fn fatal_detail() -> String {
    let filler: String = (0..250).map(|_| "😀é").collect();
    format!("programme start failed: rtmps://live.cloudflare.com:443/live/PLANTED-SWEEP-KEY {filler}")
}

/// Every session the sweep runs: each ends a different way, so all six exit reasons, every phase word
/// and both phase channels appear on real beats.
fn sessions() -> Vec<(&'static str, World)> {
    let far = u64::MAX / 2;
    let mut out = Vec::new();

    // The brief's session: boot, live on a growing byte total, then web's `ending` reply: the final
    // hold (`final`, with the page on the loopback channel), the drain and its beat.
    let mut w = World::new();
    w.boot(5_000, far);
    w.run_until(13_200);
    w.decide(Event::PhaseChannel(PhaseChannel::Loopback));
    w.decide(Event::HeartbeatReply(Desired::Ending));
    w.run_until(13_200 + Thresholds::default().final_hold_ms + 2_000);
    out.push(("ended", w));

    // Camera loss: frozen, then reconnecting, then live again; the page reports the web channel; the
    // deadline then holds and drains. A short beat interval puts every phase on a beat.
    let mut w = World::new();
    w.boot(200, 30_000);
    w.run_until(3_000);
    w.decide(Event::PhaseChannel(PhaseChannel::Web));
    w.camera = false;
    w.run_until(8_000);
    w.camera = true;
    w.run_until(30_000 + Thresholds::default().final_hold_ms + 2_000);
    out.push(("deadline", w));

    // SIGINT holds, then drains; SIGTERM drains at once.
    for (name, sig) in [("sigint", SignalKind::Int), ("sigterm", SignalKind::Term)] {
        let mut w = World::new();
        w.boot(1_000, far);
        w.run_until(4_000);
        w.decide(Event::Signal(sig));
        w.run_until(4_000 + Thresholds::default().final_hold_ms + 2_000);
        out.push((name, w));
    }

    // Refusals at bootstrap: 410 exits session_gone, the others refused.
    for (name, r) in [
        ("gone", Refusal::Gone),
        ("unauthorized", Refusal::Unauthorized),
        ("not-found", Refusal::NotFound),
        ("wrong-mode", Refusal::WrongMode),
    ] {
        let mut w = World::new();
        w.decide(Event::Tick);
        w.decide(Event::BootstrapRefused(r));
        out.push((name, w));
    }

    // A fatal error while live, and one during a drain (a second Stopped beat).
    let mut w = World::new();
    w.boot(1_000, far);
    w.run_until(2_000);
    w.decide(Event::Fatal {
        detail: Some(ExitDetail::new(fatal_detail())),
    });
    out.push(("fatal", w));
    let mut w = World::new();
    w.boot(1_000, far);
    w.run_until(2_000);
    w.decide(Event::Signal(SignalKind::Term));
    w.pending.clear(); // the drain does not finish: the fatal error lands inside it
    w.decide(Event::Fatal {
        detail: Some(ExitDetail::new(fatal_detail())),
    });
    out.push(("fatal-in-drain", w));

    // C11b: CEF's health asks for an in-place restart while live.
    let mut w = World::new();
    w.boot(1_000, far);
    w.run_until(2_000);
    w.decide(Event::CefHealth(CefHealth {
        unrecoverable: Some(1),
        ..CefHealth::default()
    }));
    out.push(("restart", w));
    out
}

/// How each sweep session must end: its final beat's `exitReason` and the process exit code. Every row
/// comes from the contract's own `exitReason` description: ended, deadline, signalled and
/// session_gone exit 0; refused exits 78; fatal exits 70; restart exits 75 (Owed 66, vendored at
/// dec7b95d9; before it the `restart` row went as `fatal` with 75, against the description).
const SESSION_ENDS: [(&str, &str, i32); 11] = [
    ("ended", "ended", 0),
    ("deadline", "deadline", 0),
    ("sigint", "signalled", 0),
    ("sigterm", "signalled", 0),
    ("gone", "session_gone", 0),
    ("unauthorized", "refused", 78),
    ("not-found", "refused", 78),
    ("wrong-mode", "refused", 78),
    ("fatal", "fatal", 70),
    ("fatal-in-drain", "fatal", 70),
    ("restart", "restart", 75),
];

#[test]
fn every_heartbeat_we_can_emit_validates_against_the_contract() {
    let v = schema_def("heartbeat");
    let mut beats = 0;
    let mut ended: Vec<&str> = Vec::new();
    let mut words: BTreeMap<String, usize> = BTreeMap::new();
    let mut exit_reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut progress = 0;
    for (name, w) in sessions() {
        assert!(
            w.exit.is_some(),
            "{name}: the session must reach Exit (beats {})",
            w.beats.len()
        );
        // Each session ends the way the contract says its path does, on its last beat.
        let (_, reason, code) = SESSION_ENDS
            .iter()
            .find(|(n, _, _)| *n == name)
            .unwrap_or_else(|| panic!("{name}: no declared end"));
        let last = w.beats.last().unwrap_or_else(|| panic!("{name}: no beat"));
        assert_eq!(
            last.state,
            BeatState::Stopped,
            "{name}: the last beat is the final one"
        );
        assert_eq!(
            heartbeat_wire(last, &Measured::default())["exitReason"],
            *reason,
            "{name}"
        );
        assert_eq!(w.exit, Some(*code), "{name}: exit code");
        ended.push(name);
        // Owed 13: a growing total never stall-swaps the output; the first build (gen 1) is the only one.
        assert!(
            w.swaps.len() <= 1 && w.swaps.iter().all(|g| *g == 1),
            "{name}: SwapSink {:?}",
            w.swaps
        );
        progress += w.progress_sent;
        for h in &w.beats {
            for m in [Measured::default(), full_measured()] {
                let wire = heartbeat_wire(h, &m);
                let errs = violations(&v, &wire);
                assert!(errs.is_empty(), "{name}: beat {wire} violates contract: {errs:?}");
                beats += 1;
            }
            let wire = heartbeat_wire(h, &Measured::default());
            *words
                .entry(format!("phase:{}", wire["programmePhase"].as_str().unwrap()))
                .or_default() += 1;
            if let Some(c) = wire.get("phaseChannel") {
                *words
                    .entry(format!("channel:{}", c.as_str().unwrap()))
                    .or_default() += 1;
            }
            if h.state == BeatState::Stopped {
                *exit_reasons
                    .entry(wire["exitReason"].as_str().unwrap().to_owned())
                    .or_default() += 1;
                if h.exit.as_ref().and_then(|e| e.detail.as_ref()).is_some() {
                    let d = wire["exitDetail"]
                        .as_str()
                        .expect("the domain's fatal text is sent");
                    assert!(
                        !d.contains("PLANTED-SWEEP-KEY") && d.chars().count() <= 100,
                        "{d}"
                    );
                    *words.entry("exitDetail".into()).or_default() += 1;
                }
            } else {
                assert!(
                    wire.get("exitReason").is_none() && wire.get("exitDetail").is_none(),
                    "{wire}"
                );
                *words.entry("non-final".into()).or_default() += 1;
            }
        }
    }
    eprintln!("sessions ended as declared: {}", ended.len());
    assert_eq!(
        ended,
        SESSION_ENDS.map(|(n, _, _)| n),
        "every declared session runs, in order"
    );
    eprintln!("heartbeats validated: {beats}; progress events sent: {progress}");
    eprintln!("beat words: {words:?}");
    eprintln!("exit beats by reason: {exit_reasons:?}");
    assert!(beats > 0, "anti-vacuity");
    assert!(progress > 0, "anti-vacuity: no OutputProgress was sent (Owed 13)");
    for w in all_phases() {
        let key = format!("phase:{}", programme_phase_wire(w));
        assert!(
            words.get(&key).copied().unwrap_or(0) > 0,
            "no beat carried {key}: {words:?}"
        );
    }
    for key in ["channel:loopback", "channel:web", "exitDetail", "non-final"] {
        assert!(
            words.get(key).copied().unwrap_or(0) > 0,
            "no beat carried {key}: {words:?}"
        );
    }
    let final_and_loopback = sessions()
        .into_iter()
        .flat_map(|(_, w)| w.beats)
        .filter(|h| {
            h.programme_phase == ProgrammePhase::Final && h.phase_channel == Some(PhaseChannel::Loopback)
        })
        .count();
    eprintln!("beats carrying final on the loopback channel: {final_and_loopback}");
    assert!(
        final_and_loopback > 0,
        "Owed 4: no beat carried final with a phase channel"
    );
    let declared = declared_words("exitReason");
    for r in &declared {
        assert!(
            exit_reasons.get(r).copied().unwrap_or(0) > 0,
            "no exit beat carried {r}: {exit_reasons:?}"
        );
    }
    assert_eq!(declared.len(), 7, "the six exit reasons and C11b's restart");
}

/// Owed 66: the vendored `heartbeat-final-restart.json` is the final beat of an in-place restart, and
/// the beat the restart path sends (the sweep's `restart` session, a dead zygote of generation 1) is
/// that fixture in its exit keys: `stopped`, `restart` and the domain's own detail.
#[test]
fn the_restart_beat_is_the_vendored_restart_fixture() {
    let v = schema_def("heartbeat");
    let want = fixture("heartbeat-final-restart.json");
    assert!(violations(&v, &want).is_empty(), "the fixture validates");
    let (_, w) = sessions()
        .into_iter()
        .find(|(n, _)| *n == "restart")
        .expect("the sweep's restart session");
    let last = w.beats.last().expect("a final beat");
    let wire = heartbeat_wire(last, &Measured::default());
    let mut checked = 0;
    for key in ["state", "exitReason", "exitDetail"] {
        assert_eq!(wire[key], want[key], "{key}: {wire} against {want}");
        checked += 1;
    }
    assert_eq!(w.exit, Some(75), "EX_TEMPFAIL");
    assert!(violations(&v, &wire).is_empty(), "{wire}");
    eprintln!("restart fixture keys checked: {checked}");
    assert_eq!(checked, 3);
}

// ---- R4 task SC1: the sponsor airings, on the vendored contract (S8, web fef4751faf) ----
//
// Web's S8 declares `airings` and `airingsDropped` on the heartbeat (`RelayAiring`, P6), and its
// fixtures carry them: `heartbeat-airings.json` (a break card and a scene carousel showing, each with
// its end, the scene's cut short), `heartbeat-invalid-airing-unknown-key.json` (one key the page never
// writes, which refuses the whole beat) and `heartbeat-full.json` (`airingsDropped` alone). These tests
// read that def and those fixtures; the provisional schema and fixture SC1 built before S8 was vendored
// are gone. The vendored commit is web main's (4c9e29760c): its `style` enum carries `chip` and its
// `source` enum `title`, which no vendored fixture uses, so the tests below build those items.

/// The vendored heartbeat's `airings` array (its `anyOf`'s array branch).
fn airings_def() -> Value {
    contract()["$defs"]["heartbeat"]["properties"]["airings"]["anyOf"]
        .as_array()
        .and_then(|a| a.iter().find(|b| b["type"] == "array"))
        .cloned()
        .expect("airings: an array branch")
}

/// The vendored item whose `kind` is `kind`, from the array's `oneOf`.
fn airing_item(kind: &str) -> Value {
    airings_def()["items"]["oneOf"]
        .as_array()
        .expect("items: a oneOf")
        .iter()
        .find(|i| i["properties"]["kind"]["const"] == kind)
        .cloned()
        .unwrap_or_else(|| panic!("no {kind} item"))
}

/// The page's line for one wire item: the item without `kind`, after its signal (web's `sponsorLine`).
fn page_line(item: &Value) -> String {
    let mut body = item.as_object().expect("an item").clone();
    let kind = body.remove("kind").expect("a kind");
    format!("seazn:sponsor:{} {}", kind.as_str().unwrap(), Value::Object(body))
}

fn a_start(n: usize) -> AiringLine {
    AiringLine::start(
        format!("{n}:sponsor.set_break"),
        "card".to_owned(),
        AiringStyle::LowerThird,
        AiringSource::Rotation,
        Some("set_break".to_owned()),
        "2026-10-31T12:00:00.000Z".to_owned(),
    )
    .unwrap()
}

/// What the vendored def declares is what the reader reads and the beat writes: both keys optional
/// on a strict beat; at most `AIRING_BUFFER_CAP` items; each item's keys, less the `kind` the
/// compositor tags, exactly the reader's; the domain's length bounds; and the two word tables.
#[test]
fn the_vendored_airings_are_the_readers_shape() {
    let hb = &contract()["$defs"]["heartbeat"];
    assert_eq!(
        hb["additionalProperties"], false,
        "the beat refuses an unknown key"
    );
    let required = hb["required"].as_array().expect("required");
    assert!(
        !required.iter().any(|k| k == "airings" || k == "airingsDropped"),
        "both keys are optional: a beat with neither is the one the compositor sends with the airings off"
    );
    assert_eq!(airings_def()["maxItems"].as_u64(), Some(AIRING_BUFFER_CAP as u64));
    let (start, end) = (airing_item("start"), airing_item("end"));
    let mut checked = 0;
    for (item, keys) in [(&start, &START_KEYS[..]), (&end, &END_KEYS[..])] {
        assert_eq!(item["additionalProperties"], false, "a strict item");
        let names = |v: &Value| -> Vec<String> {
            let mut n: Vec<String> = match v {
                Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
                Value::Object(o) => o.keys().cloned().collect(),
                _ => panic!("{v}"),
            };
            n.retain(|k| k != "kind");
            n.sort();
            n
        };
        let mut want: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
        want.sort();
        assert_eq!(names(&item["required"]), want, "required");
        assert_eq!(names(&item["properties"]), want, "properties");
        checked += 1;
    }
    for (item, key) in [(&start, "momentId"), (&start, "cardId"), (&end, "momentId")] {
        assert_eq!(
            item["properties"][key]["maxLength"].as_u64(),
            Some(AIRING_ID_MAX_UNITS as u64),
            "{key}"
        );
        checked += 1;
    }
    let break_kind = start["properties"]["breakKind"]["anyOf"]
        .as_array()
        .expect("breakKind: a string or null");
    assert!(break_kind.iter().any(|b| b["type"] == "null"));
    assert_eq!(
        break_kind
            .iter()
            .find(|b| b["type"] == "string")
            .and_then(|b| b["maxLength"].as_u64()),
        Some(AIRING_BREAK_KIND_MAX_UNITS as u64)
    );
    checked += 1;
    let words = |table: &[&str]| {
        let mut w: Vec<String> = table.iter().map(|w| (*w).to_owned()).collect();
        w.sort();
        w
    };
    for (key, table) in [
        ("style", words(&STYLE_WORDS.map(|(_, w)| w))),
        ("source", words(&SOURCE_WORDS.map(|(_, w)| w))),
    ] {
        let mut declared: Vec<String> = start["properties"][key]["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("{key}: an enum"))
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        declared.sort();
        assert_eq!(declared, table, "{key}");
        checked += 1;
    }
    assert!(
        hb["properties"]["airingsDropped"]["anyOf"]
            .as_array()
            .is_some_and(|a| a.iter().any(|b| b["type"] == "integer" && b["minimum"] == 0)),
        "airingsDropped: an integer from 0"
    );
    checked += 1;
    eprintln!("airings declarations checked against the reader: {checked}");
    // 2 key sets, 3 id bounds, the break kind, 2 word tables, the dropped count.
    assert_eq!(checked, 9);
}

/// Every vendored heartbeat fixture gets the verdict its name declares from the vendored def: an
/// `invalid-` one is refused, every other one taken, the airings pair among them.
#[test]
fn every_heartbeat_fixture_gets_the_verdict_its_name_declares() {
    let v = schema_def("heartbeat");
    let (mut taken, mut refused) = (Vec::new(), Vec::new());
    for e in std::fs::read_dir(fixtures_dir()).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        let Some(rest) = name.strip_prefix("heartbeat-") else {
            continue;
        };
        let errs = violations(&v, &fixture(&name));
        if rest.starts_with("invalid-") {
            assert!(!errs.is_empty(), "{name} was taken");
            refused.push(name);
        } else {
            assert!(errs.is_empty(), "{name}: {errs:?}");
            taken.push(name);
        }
    }
    eprintln!(
        "heartbeat fixtures judged: {} taken, {} refused",
        taken.len(),
        refused.len()
    );
    for want in ["heartbeat-airings.json", "heartbeat-full.json"] {
        assert!(taken.iter().any(|n| n == want), "{want} is not among {taken:?}");
    }
    assert!(
        refused
            .iter()
            .any(|n| n == "heartbeat-invalid-airing-unknown-key.json"),
        "{refused:?}"
    );
    // The vendored counts today: 9 taken (the camera's two among them), 6 refused (the give-up reason's
    // among them). A fixture deleted from the directory, and its pin with it, fails here.
    assert!(
        taken.len() >= 9 && refused.len() >= 6,
        "anti-vacuity: {taken:?} {refused:?}"
    );
    for want in ["heartbeat-camera.json", "heartbeat-camera-picture.json"] {
        assert!(taken.iter().any(|n| n == want), "{want} is not among {taken:?}");
    }
    assert!(
        refused
            .iter()
            .any(|n| n == "heartbeat-invalid-give-up-reason.json"),
        "{refused:?}"
    );
}

/// The vendored camera fixtures, written by an input beat: each is the beat the report and the
/// measurements that describe it produce (every key of the fixture is the wire's: the give-up's two
/// keys, the received rates, the loss totals with a measured 0, the picture's pair), the whole beat
/// validates, and a default beat (`RELAY_INPUT_BEAT` unset) carries none of the fixture's camera keys.
/// The invalid fixture is a one-field edit of the first: a reason outside the words the compositor writes.
#[test]
fn the_vendored_camera_fixtures_round_trip_through_an_input_beat() {
    let v = schema_def("heartbeat");
    let camera_keys = proposed_input_keys();
    let cases = [
        (
            "heartbeat-camera.json",
            HealthReport {
                state: BeatState::Playing,
                programme_phase: ProgrammePhase::Reconnecting,
                input: LinkStatus::Backoff,
                input_give_up: Some(GiveUp {
                    gen: 3,
                    reason: GiveUpReason::Stalled,
                }),
                ..report()
            },
            Measured {
                input_received_fps: Some(27.9),
                input_received_kbps: Some(2_150),
                input_withheld_spans: Some(2),
                input_queue_overruns: Some(0),
                ..Measured::default()
            },
        ),
        (
            "heartbeat-camera-picture.json",
            HealthReport {
                state: BeatState::Playing,
                programme_phase: ProgrammePhase::Live,
                input: LinkStatus::Connected,
                output: LinkStatus::Connected,
                ..report()
            },
            Measured {
                input_received_fps: Some(29.9),
                input_received_kbps: Some(1_512),
                input_picture: Some(PictureSize {
                    width: 1_280,
                    height: 720,
                }),
                ..Measured::default()
            },
        ),
    ];
    let (mut matched, mut off) = (0, 0);
    for (name, h, m) in &cases {
        let want = fixture(name);
        let on = heartbeat_wire_input(h, m);
        let default = heartbeat_wire(h, m);
        for (key, value) in want.as_object().expect("an object") {
            assert_eq!(&on[key.as_str()], value, "{name} {key}: {on}");
            matched += 1;
            if camera_keys.contains_key(key) {
                assert!(
                    default.get(key).is_none(),
                    "{name}: a default beat carries {key}: {default}"
                );
                off += 1;
            }
        }
        assert!(violations(&v, &on).is_empty(), "{name}: {on}");
        assert!(violations(&v, &default).is_empty(), "{name}: {default}");
    }
    // The refused one: one reason word the compositor never writes, and nothing else.
    let bad = fixture("heartbeat-invalid-give-up-reason.json");
    assert!(!violations(&v, &bad).is_empty(), "the contract took {bad}");
    let word = bad["inputGiveUpReason"].as_str().expect("the reason's word");
    assert!(
        all_give_up_reasons().into_iter().all(|r| give_up_wire(r) != word),
        "{word} is a word the compositor writes"
    );
    let mut cleaned = bad.clone();
    cleaned["inputGiveUpReason"] = Value::from("stalled");
    assert_eq!(
        cleaned,
        fixture("heartbeat-camera.json"),
        "the one reason is the only difference"
    );
    eprintln!("camera fixture keys matched: {matched}; kept off a default beat: {off}");
    // 9 keys in the first, 8 in the second; the camera's own are 6 and 4 of them.
    assert_eq!(matched, 9 + 8);
    assert_eq!(off, 6 + 4);
}

/// The vendored fixture's airings, written by the page as lines, read by the reader, held by the
/// buffer and written on a beat: every key of the fixture is the beat's (its `airingsDropped: 0` is
/// the measured zero that rides with lines), and the beat validates.
#[test]
fn the_vendored_heartbeat_airings_fixture_round_trips() {
    let want = fixture("heartbeat-airings.json");
    let items = want["airings"].as_array().expect("airings");
    assert_eq!(
        items.len(),
        4,
        "a break card and a scene showing, each with its end"
    );
    let mut buffer = AiringBuffer::default();
    for item in items {
        let line = page_line(item);
        let read = parse_sponsor_line(&line).unwrap_or_else(|| panic!("not a sponsor line: {line}"));
        buffer.push(read.unwrap_or_else(|e| panic!("{line}: refused {e:?}")));
    }
    let report = HealthReport {
        state: BeatState::Playing,
        programme_phase: ProgrammePhase::Live,
        ..report()
    };
    let wire = heartbeat_wire_with(&report, &Measured::default(), &buffer.take_for_beat());
    let mut checked = 0;
    for (key, value) in want.as_object().expect("an object") {
        assert_eq!(&wire[key.as_str()], value, "{key}: {wire}");
        checked += 1;
    }
    let errs = violations(&schema_def("heartbeat"), &wire);
    assert!(errs.is_empty(), "{errs:?}");
    eprintln!(
        "airing items round-tripped: {}; fixture keys matched: {checked}",
        items.len()
    );
    assert_eq!(checked, 4, "state, programmePhase, airings, airingsDropped");
}

/// The vendored refusal: one key the page never writes (`sponsorName`) on the first item refuses the
/// whole beat (item and beat are strict). The reader refuses that line before it is buffered, and
/// takes the other three; less that key, the fixture is the good one.
#[test]
fn the_vendored_unknown_key_line_is_refused_before_it_is_buffered() {
    let bad = fixture("heartbeat-invalid-airing-unknown-key.json");
    assert!(!violations(&schema_def("heartbeat"), &bad).is_empty());
    let mut cleaned = bad.clone();
    cleaned["airings"][0]
        .as_object_mut()
        .unwrap()
        .remove("sponsorName")
        .expect("the planted key");
    assert_eq!(
        cleaned,
        fixture("heartbeat-airings.json"),
        "the one key is the only difference"
    );
    let mut checked = 0;
    for (i, item) in bad["airings"].as_array().unwrap().iter().enumerate() {
        let read = parse_sponsor_line(&page_line(item)).expect("a sponsor line");
        if i == 0 {
            assert_eq!(read, Err(LineRefusal::KeySet), "{item}");
        } else {
            assert!(read.is_ok(), "{i}: {read:?}");
        }
        checked += 1;
    }
    eprintln!("unknown-key fixture lines read: {checked}");
    assert_eq!(checked, 4);
}

/// No airings, no keys: a beat with an empty batch is the beat without one, key for key (what every
/// beat is while the keys are off).
#[test]
fn a_beat_with_no_airings_carries_neither_key() {
    let mut checked = 0;
    for (r, m) in [
        (report(), Measured::default()),
        (report(), full_measured()),
        (stopped(ExitReason::Ended, Some("drained")), full_measured()),
    ] {
        let with = heartbeat_wire_with(&r, &m, &AiringBatch::default());
        assert!(
            with.get("airings").is_none() && with.get("airingsDropped").is_none(),
            "{with}"
        );
        assert!(
            violations(&schema_def("heartbeat"), &with).is_empty(),
            "the vendored def takes it: {with}"
        );
        checked += 1;
    }
    eprintln!("beats without airings checked: {checked}");
    assert_eq!(checked, 3);
}

/// Fix round 1, m2: with no line to carry but a dropped total above 0 (lines a refused beat carried),
/// the beat carries `airingsDropped` alone, as the vendored `heartbeat-full.json` does, and the
/// vendored def takes it.
#[test]
fn a_beat_with_only_a_dropped_total_carries_airings_dropped_alone() {
    let full = fixture("heartbeat-full.json");
    assert!(
        full.get("airings").is_none() && full["airingsDropped"].as_u64().is_some_and(|n| n > 0),
        "web's full beat carries the count alone: {full}"
    );
    let mut buffer = AiringBuffer::default();
    buffer.push(a_start(1));
    buffer.push(a_start(2));
    let refused = buffer.take_for_beat();
    assert_eq!(buffer.drop_refused(&refused), 2);
    let batch = buffer.take_for_beat();
    assert!(batch.is_empty() && batch.dropped() == 2);
    let mut checked = 0;
    for r in [report(), stopped(ExitReason::Ended, Some("drained"))] {
        let wire = heartbeat_wire_with(&r, &Measured::default(), &batch);
        assert!(wire.get("airings").is_none(), "no line, no airings: {wire}");
        assert_eq!(wire["airingsDropped"], 2, "{wire}");
        let errs = violations(&schema_def("heartbeat"), &wire);
        assert!(errs.is_empty(), "{errs:?}");
        checked += 1;
    }
    eprintln!("dropped-only beats checked: {checked}");
    assert_eq!(checked, 2);
}

/// PR C final review, I1: web main before R4 PR A, strict and without the airings keys (the vendored
/// heartbeat def with `airings` and `airingsDropped` taken out), refuses a beat carrying the count
/// alone, so every such beat would be lost. Web refusing that beat shuts the buffer, and the next beat,
/// periodic or final, carries neither key: the pre-R4 def takes it, and so does the vendored one.
#[test]
fn after_a_refused_count_the_next_beat_is_one_web_without_the_keys_takes() {
    let doc = contract();
    let mut defs = doc["$defs"].clone();
    let props = defs["heartbeat"]["properties"]
        .as_object_mut()
        .expect("the heartbeat's properties");
    for key in ["airings", "airingsDropped"] {
        assert!(props.remove(key).is_some(), "the vendored def declares {key}");
    }
    assert_eq!(
        defs["heartbeat"]["additionalProperties"], false,
        "web's heartbeat is strict"
    );
    let pre_r4 = jsonschema::validator_for(
        &json!({ "$schema": doc["$schema"], "$defs": defs, "$ref": "#/$defs/heartbeat" }),
    )
    .expect("schema compiles");
    let mut buffer = AiringBuffer::default();
    buffer.push(a_start(1));
    let lines = buffer.take_for_beat();
    assert_eq!(buffer.drop_refused(&lines), 1);
    let count = buffer.take_for_beat();
    assert!(count.carries_only_the_count());
    let mut checked = 0;
    for r in [report(), stopped(ExitReason::Ended, Some("drained"))] {
        let refused = heartbeat_wire_with(&r, &Measured::default(), &count);
        assert!(
            !violations(&pre_r4, &refused).is_empty(),
            "pre-R4 web refuses the count: {refused}"
        );
        checked += 1;
    }
    assert_eq!(buffer.drop_refused(&count), 0);
    assert!(buffer.is_shut());
    assert!(!buffer.push(a_start(2)), "nothing held once shut");
    for r in [report(), stopped(ExitReason::Ended, Some("drained"))] {
        let wire = heartbeat_wire_with(&r, &Measured::default(), &buffer.take_for_beat());
        assert!(
            wire.get("airings").is_none() && wire.get("airingsDropped").is_none(),
            "{wire}"
        );
        let errs = violations(&pre_r4, &wire);
        assert!(errs.is_empty(), "pre-R4 web takes it: {errs:?}");
        assert!(violations(&schema_def("heartbeat"), &wire).is_empty(), "{wire}");
        checked += 1;
    }
    eprintln!("beats checked against web without the keys: {checked}");
    assert_eq!(checked, 4);
}

/// The largest beat the buffer can give: 64 lines at web's bounds (ids of 80 UTF-16 units, a break
/// kind of 40), every style and source in every pairing (the vendored enums' own words, so a word the
/// contract declares and the beat never writes is a red), both kinds, and the largest dropped count, on
/// a periodic and a final beat. Each validates against the vendored def.
#[test]
fn every_airings_beat_we_can_emit_validates() {
    let id = |n: usize| format!("{n:02}{}", "m".repeat(78));
    let styles = [AiringStyle::LowerThird, AiringStyle::Banner, AiringStyle::Chip];
    let sources = [
        AiringSource::Rotation,
        AiringSource::Scene,
        AiringSource::Operator,
        AiringSource::Title,
    ];
    let mut buffer = AiringBuffer::default();
    let mut starts = 0;
    for n in 0..AIRING_BUFFER_CAP {
        let line = if n % 4 == 3 {
            AiringLine::end(id(n), "2026-10-31T12:00:00Z".to_owned(), n % 8 == 3)
        } else {
            // The k-th start: the look cycles fastest, the source every third, so 48 starts give each
            // of the 12 pairs four times.
            starts += 1;
            let k = starts - 1;
            AiringLine::start(
                id(n),
                "c".repeat(80),
                styles[k % 3],
                sources[(k / 3) % 4],
                (n % 5 != 0).then(|| "b".repeat(40)),
                "2026-10-31T12:00:00.123456Z".to_owned(),
            )
        };
        buffer.push(line.expect("at web's bounds"));
    }
    assert_eq!(starts, 48);
    let batch = buffer.take_for_beat();
    assert_eq!(batch.lines().len(), 64);
    let v = schema_def("heartbeat");
    let mut checked = 0;
    for r in [report(), stopped(ExitReason::Fatal, Some("boom"))] {
        let wire = heartbeat_wire_with(&r, &full_measured(), &batch);
        assert_eq!(wire["airings"].as_array().map(Vec::len), Some(64));
        assert_eq!(
            wire["airingsDropped"], 0,
            "a measured zero rides with the airings"
        );
        let errs = violations(&v, &wire);
        assert!(errs.is_empty(), "{errs:?}");
        checked += 1;
    }
    // A dropped total past the cap rides as counted (a u32: always inside the contract's maximum).
    let mut full = AiringBuffer::default();
    for n in 0..AIRING_BUFFER_CAP + 3 {
        full.push(a_start(n));
    }
    let wire = heartbeat_wire_with(&report(), &Measured::default(), &full.take_for_beat());
    assert_eq!(wire["airingsDropped"], 3);
    assert!(violations(&v, &wire).is_empty());
    checked += 1;
    let wire = heartbeat_wire_with(&report(), &Measured::default(), &batch);
    let kinds = batch_kinds(&wire);
    assert!(
        kinds.contains(&"start") && kinds.contains(&"end"),
        "both kinds: {kinds:?}"
    );
    // Every word the vendored enums declare was written, and each pairing at least once.
    let written = |key: &str| -> Vec<String> {
        let mut w: Vec<String> = wire["airings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i[key].as_str().map(str::to_owned))
            .collect();
        w.sort();
        w.dedup();
        w
    };
    let declared = |key: &str| -> Vec<String> {
        let mut d: Vec<String> = airing_item("start")["properties"][key]["enum"]
            .as_array()
            .expect("an enum")
            .iter()
            .filter_map(|w| w.as_str().map(str::to_owned))
            .collect();
        d.sort();
        d
    };
    assert_eq!(
        written("style"),
        declared("style"),
        "every declared look is written"
    );
    assert_eq!(
        written("source"),
        declared("source"),
        "every declared source is written"
    );
    let mut pairs: Vec<(String, String)> = wire["airings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "start")
        .map(|i| {
            (
                i["style"].as_str().unwrap().to_owned(),
                i["source"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    pairs.sort();
    pairs.dedup();
    assert_eq!(pairs.len(), 12, "every look with every source: {pairs:?}");
    checked += 1;
    eprintln!("airings beats validated: {checked}");
    assert_eq!(checked, 4);
}

/// Per-sport overlay T4: web's vendored `style` enum carries `chip` and its `source` enum `title`, and no
/// vendored fixture uses either, so the vendored good fixture is edited into them. A partner card's
/// start (`chip`, from `heartbeat-airings.json`'s break card) and a title sponsor's major break
/// (`banner`, `title`) go page line, reader, buffer and beat and come out as the same items, words
/// typed here (web's `SPONSOR_STYLES` and source enum), and the beat validates. A second beat taken
/// before any 2xx carries the same lines again (web upserts on the moment id), and the 2xx empties the
/// buffer, as for any card.
#[test]
fn a_chip_and_a_title_airing_go_from_the_page_to_the_beat_and_validate() {
    let v = schema_def("heartbeat");
    let mut want = fixture("heartbeat-airings.json");
    // Item 0 is a break card's start, item 2 a carousel showing's: a partner card in each, and a title
    // sponsor's major break as the break card's source.
    want["airings"][0]["style"] = json!("chip");
    want["airings"][0]["source"] = json!("title");
    want["airings"][2]["style"] = json!("chip");
    assert!(
        violations(&v, &want).is_empty(),
        "the vendored def takes chip and title: {:?}",
        violations(&v, &want)
    );
    let mut buffer = AiringBuffer::default();
    for item in want["airings"].as_array().expect("airings") {
        let line = page_line(item);
        let read = parse_sponsor_line(&line).unwrap_or_else(|| panic!("not a sponsor line: {line}"));
        assert!(buffer.push(read.unwrap_or_else(|e| panic!("{line}: refused {e:?}"))));
    }
    let report = HealthReport {
        state: BeatState::Playing,
        programme_phase: ProgrammePhase::Live,
        ..report()
    };
    let mut checked = 0;
    let first = buffer.take_for_beat();
    for taken in [&first, &buffer.take_for_beat()] {
        let wire = heartbeat_wire_with(&report, &Measured::default(), taken);
        assert_eq!(wire["airings"], want["airings"], "a beat before any 2xx");
        assert_eq!(wire["airings"][0]["style"], "chip");
        assert_eq!(wire["airings"][0]["source"], "title");
        assert_eq!(wire["airings"][2]["style"], "chip");
        assert_eq!(wire["airings"][2]["source"], "scene");
        let errs = violations(&v, &wire);
        assert!(errs.is_empty(), "{errs:?}");
        checked += 1;
    }
    buffer.ack_2xx(&first);
    let after = heartbeat_wire_with(&report, &Measured::default(), &buffer.take_for_beat());
    assert!(
        after.get("airings").is_none() && after.get("airingsDropped").is_none(),
        "a 2xx empties the buffer: {after}"
    );
    assert!(violations(&v, &after).is_empty(), "{after}");
    checked += 1;
    eprintln!("chip and title beats checked: {checked}");
    assert_eq!(checked, 3);
}

fn batch_kinds(wire: &Value) -> Vec<&str> {
    wire["airings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect()
}

/// A named edit of a valid wire.
type Edit = (&'static str, fn(&mut Value));

/// The vendored def is a real bound, not a pass-all: each edit of the good fixture is refused (so the
/// "validates" tests above can fail).
#[test]
fn the_vendored_airings_def_refuses_each_shape_web_refuses() {
    let v = schema_def("heartbeat");
    let good = fixture("heartbeat-airings.json");
    assert!(violations(&v, &good).is_empty());
    let edits: Vec<Edit> = vec![
        ("an unknown key", |w| w["airings"][0]["extra"] = json!(1)),
        ("breakKind absent", |w| {
            w["airings"][0].as_object_mut().unwrap().remove("breakKind");
        }),
        ("no kind", |w| {
            w["airings"][1].as_object_mut().unwrap().remove("kind");
        }),
        ("an unknown kind", |w| w["airings"][1]["kind"] = json!("middle")),
        ("an end with a start's key", |w| {
            w["airings"][1]["cardId"] = json!("c")
        }),
        ("a style S8 lacks", |w| w["airings"][0]["style"] = json!("big")),
        ("a source S8 lacks", |w| {
            w["airings"][2]["source"] = json!("manual")
        }),
        ("a look cased wrong", |w| w["airings"][0]["style"] = json!("Chip")),
        ("a source spelled in the plural", |w| {
            w["airings"][0]["source"] = json!("titles")
        }),
        ("a source word as the look", |w| {
            w["airings"][0]["style"] = json!("title")
        }),
        ("a look word as the source", |w| {
            w["airings"][2]["source"] = json!("chip")
        }),
        ("a moment id of 81", |w| {
            w["airings"][0]["momentId"] = json!("m".repeat(81))
        }),
        ("a break kind of 41", |w| {
            w["airings"][0]["breakKind"] = json!("b".repeat(41))
        }),
        ("cutShort a string", |w| {
            w["airings"][1]["cutShort"] = json!("false")
        }),
        ("an offset instant", |w| {
            w["airings"][0]["at"] = json!("2026-10-31T14:02:11.250+00:00")
        }),
        ("an instant with no zone", |w| {
            w["airings"][3]["at"] = json!("2026-10-31T14:02:26.410")
        }),
        ("65 items", |w| {
            let one = w["airings"][0].clone();
            w["airings"] = Value::Array(vec![one; 65]);
        }),
        ("a negative dropped", |w| w["airingsDropped"] = json!(-1)),
        ("a fractional dropped", |w| w["airingsDropped"] = json!(1.5)),
    ];
    let mut checked = 0;
    for (what, edit) in &edits {
        let mut w = good.clone();
        edit(&mut w);
        assert!(
            !violations(&v, &w).is_empty(),
            "{what}: the vendored def took {w}"
        );
        checked += 1;
    }
    eprintln!("vendored airings refusals checked: {checked}");
    assert_eq!(checked, edits.len());
    assert_eq!(checked, 19);
}

/// Web's published `at` rule (zod's `datetime()` regex, on both items) is the domain's: for each
/// instant, the vendored pattern and `is_utc_instant` give one verdict. Neither side is computed from
/// the other.
#[test]
fn the_vendored_instant_pattern_is_the_domains_rule() {
    let pattern = airing_item("start")["properties"]["at"]["pattern"].clone();
    assert!(pattern.is_string(), "the start's at has a pattern");
    assert_eq!(
        airing_item("end")["properties"]["at"]["pattern"],
        pattern,
        "one rule for both items"
    );
    let rule = jsonschema::validator_for(&json!({ "type": "string", "pattern": pattern }))
        .expect("the pattern compiles");
    let instants = [
        "2026-10-31T12:00:00.000Z",
        "2026-10-31T12:00:00Z",
        "2026-10-31T12:00Z",
        "2026-10-31T12:00:00.123456789Z",
        "2026-10-31T23:59:59.999Z",
        "2024-02-29T00:00:00Z",
        "2000-02-29T00:00:00Z",
        "2026-04-30T00:00:00Z",
        "2026-02-29T00:00:00Z",
        "1900-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-10-32T00:00:00Z",
        "2026-10-31T24:00:00Z",
        "2026-10-31T12:60:00Z",
        "2026-10-31T12:00:60Z",
        "2026-10-31T12:00:00.Z",
        "2026-10-31T12:00:00.000",
        "2026-10-31T12:00:00.000+00:00",
        "2026-10-31T12:00:00.000z",
        "2026-10-31 12:00:00.000Z",
        "2026-10-31T12Z",
        "2026-10-31",
        "+2026-10-31T12:00:00Z",
        "2026-10-31T12:00:00.000Z ",
        "",
    ];
    let (mut taken, mut refused) = (0, 0);
    for s in instants {
        let published = rule.is_valid(&json!(s));
        assert_eq!(published, is_utc_instant(s), "{s:?}");
        if published {
            taken += 1;
        } else {
            refused += 1;
        }
    }
    eprintln!(
        "instants judged by both rules: {} ({taken} taken, {refused} refused)",
        instants.len()
    );
    assert!(taken >= 7 && refused >= 15, "anti-vacuity: both verdicts");
}

/// SC1 concern 6, settled on the vendored def: JSON Schema's `maxLength` counts code points, while
/// zod's `.max(80)`, which web runs, counts UTF-16 units. The reader counts zod's (`domain::airings`),
/// so it is the stricter side: an id of 41 "😀" (82 units, 41 code points) passes the published def but
/// is refused before it is buffered, and web never sees it; one of 40 passes both.
#[test]
fn the_reader_counts_zods_units_where_the_published_length_counts_code_points() {
    let v = schema_def("heartbeat");
    let mut checked = 0;
    for (n, reader_takes) in [(40, true), (41, false)] {
        let mut wire = fixture("heartbeat-airings.json");
        wire["airings"][0]["momentId"] = json!("😀".repeat(n));
        assert!(
            violations(&v, &wire).is_empty(),
            "{n}: the published def counts code points"
        );
        let read = parse_sponsor_line(&page_line(&wire["airings"][0])).expect("a sponsor line");
        assert_eq!(read.is_ok(), reader_takes, "{n}: {read:?}");
        checked += 1;
    }
    assert_eq!(checked, 2);
}
