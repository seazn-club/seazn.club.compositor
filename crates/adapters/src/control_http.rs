//! The live control plane (C07; spec §5): the session GET and the heartbeat POST to R1, over HTTPS,
//! with the job token as a bearer. The wire is the vendored contract `contracts/relay-job.v1.json`
//! (`tests/contract.rs` pins it and validates every beat against it).
//!
//! **Classification** (C07 brief "Status mapping", amended 2026-10-18 for the heartbeat 410):
//! - the GET: 200 with a composed session in the house envelope → `Ok`; 401, 404, 410 →
//!   `Refused`; a 200 that is JSON but not a composed session's envelope → `Refused(WrongMode)`;
//!   anything else (a 5xx, any other status, a redirect, a body that did not arrive as JSON, a network
//!   error, a timeout) → `Transient`, which the domain retries on its back-off.
//! - the POST: 200 with a heartbeat reply → `Ok(Reply)`, its `desiredState` and, when it carries a
//!   value the contract admits, its `phoneLiveEdge` (Owed 108 fix (b); any other value reads as no
//!   counter, never as a failed beat); **410 → `Gone`, on every beat, the final one included**;
//!   everything else → `Transport`.
//!
//! **Secrets** (AGENTS.md §7). The job token goes into the `Authorization` header and nowhere else:
//! never into a URL, an error or `Debug`. No error carries a response body (the session's body holds
//! the stream key and the SRT credentials), and every error text passes through `redact`. Redirects
//! are never followed, so the token and the call never go anywhere but `APP_URL`.
use std::fmt;
use std::io::Read;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use app::ports::{
    redacted_origin, ControlPlane, FetchError, FrameUpload, FrameUploadError, HeartbeatError, InputSpec,
    Measured, PictureSize, Reply, SessionConfig, TargetSpec, FINAL_BEAT_TIMEOUT_MS,
};
use domain::airings::{AiringBatch, AiringLine};
use domain::config::{OutputProfile, FRAME_UPLOAD_TIMEOUT_MS};
use domain::frame_grab::is_path_segment;
use domain::health::{BeatState, ExitDetail, GraphicsStatus, HealthReport, LinkStatus, PhaseChannel};
use domain::input_link::GiveUpReason;
use domain::ladder::Rung;
use domain::lifecycle::ExitReason;
use domain::programme::ProgrammePhase;
use domain::supervisor::{Desired, Refusal};
use serde_json::{Map, Value};

use crate::redact::Scrubber;
use crate::sponsor_line::{source_word, style_word};

/// The contract's `maximum` on every integer it declares (2^53 − 1, the largest integer a JSON
/// number carries exactly; `relay-job.v1.json`). A counter is written at most at it: a larger value
/// would be a 400, and the beat lost.
const JSON_MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
/// The contract's `exitDetail` `maxLength` (100 characters, i.e. Unicode scalar values; F-006, #966
/// review M1): within it, any text fits web's zod bound of 200 UTF-16 units.
const EXIT_DETAIL_MAX_CHARS: usize = 100;
/// The contract's `maximum` on `inputWidth` and `inputHeight` (16 384 px a side; their `minimum` is 1;
/// `relay-job.v1.json`, vendored at 4c9e29760c, where web declares them). A size outside them is no
/// camera's: it would be a 400 and the beat lost, so neither side is sent.
const INPUT_PICTURE_MAX_PX: u32 = 16_384;
/// The most of a reply body read. The contract's largest reply, the session, is about 1 KiB; this
/// bounds what a misbehaving server can make the compositor buffer (AGENTS.md §4: nothing unbounded).
/// A longer body reads as cut, which is transient.
const MAX_REPLY_BYTES: u64 = 64 * 1024;

/// The beat's `programmePhase` word (contract `heartbeat.programmePhase`, `phaseReply.phase`). C12's
/// loopback phase endpoint reuses it, so the two channels name a phase identically (plan,
/// "Amendments 2026-10-15"; `docs/_INDEX.md` Owed 4).
pub fn programme_phase_wire(p: ProgrammePhase) -> &'static str {
    match p {
        ProgrammePhase::Waiting => "waiting",
        ProgrammePhase::Live => "live",
        ProgrammePhase::Frozen => "frozen",
        ProgrammePhase::Reconnecting => "reconnecting",
        ProgrammePhase::Final => "final",
    }
}

fn state_wire(s: BeatState) -> &'static str {
    match s {
        BeatState::Starting => "starting",
        BeatState::Playing => "playing",
        BeatState::Stalled => "stalled",
        BeatState::Stopped => "stopped",
    }
}

fn link_wire(l: LinkStatus) -> &'static str {
    match l {
        LinkStatus::Connecting => "connecting",
        LinkStatus::Connected => "connected",
        LinkStatus::Backoff => "backoff",
    }
}

fn graphics_wire(g: GraphicsStatus) -> &'static str {
    match g {
        GraphicsStatus::Starting => "starting",
        GraphicsStatus::Ready => "ready",
        GraphicsStatus::Restarting => "restarting",
        GraphicsStatus::Failed => "failed",
    }
}

/// Owed 20 (owner 2026-10-18): the ladder has two rungs, and the contract two words.
fn rung_wire(r: Rung) -> &'static str {
    match r {
        Rung::Full => "full",
        Rung::OverlayHalfRate => "overlay_half_rate",
    }
}

fn phase_channel_wire(c: PhaseChannel) -> &'static str {
    match c {
        PhaseChannel::Loopback => "loopback",
        PhaseChannel::Web => "web",
    }
}

/// The snake_case of `ExitReason` (contract `heartbeat.exitReason`).
///
/// C11b's in-place restart is `restart` (Owed 66): web's #1000 (`seazn.club` `dec7b95d9`) added the
/// word to its strict beat enum and runs it as an in-place restart, not a crash (until then it rode
/// `fatal`). The beat's `exitDetail` still names the cause (`restart in place: …`).
fn exit_reason_wire(r: ExitReason) -> &'static str {
    match r {
        ExitReason::Ended => "ended",
        ExitReason::Deadline => "deadline",
        ExitReason::Signalled => "signalled",
        ExitReason::SessionGone => "session_gone",
        ExitReason::Refused => "refused",
        ExitReason::Fatal => "fatal",
        ExitReason::Restart => "restart",
    }
}

/// The beat's `inputGiveUpReason` (C2, S4): why the camera generation `inputGiveUpGen` was given up,
/// in the words the driver's `input give up` line uses.
pub fn give_up_wire(r: GiveUpReason) -> &'static str {
    match r {
        GiveUpReason::ConnectTimeout => "connect_timeout",
        GiveUpReason::Stalled => "stalled",
        GiveUpReason::PhoneLiveDiscard => "phone_live_discard",
        GiveUpReason::HoldEnd => "hold_end",
        GiveUpReason::Eos => "eos",
        GiveUpReason::Error => "error",
    }
}

fn int(n: u64) -> Value {
    Value::from(n.min(JSON_MAX_SAFE_INTEGER))
}

/// A measurement the contract admits: finite and not negative (`minimum: 0`). Anything else is not a
/// value we know, so the key is left out.
fn measurement(x: Option<f64>) -> Option<Value> {
    x.filter(|v| v.is_finite() && *v >= 0.0).map(Value::from)
}

/// The picture size the contract admits: each side a whole number from 1 to `INPUT_PICTURE_MAX_PX`.
fn picture_fits(p: &PictureSize) -> bool {
    let side = 1..=INPUT_PICTURE_MAX_PX;
    side.contains(&p.width) && side.contains(&p.height)
}

/// The beat's `fps` (the programme's real output rate over the beat window, Owed 86), a measurement
/// sent to one decimal: the coordinator's decision, 2026-10-24, on the PR #69 review's I2, so R1's
/// chip reads "30 fps" or "11.5 fps", never the raw f64. Rounded after the measurement check, so a
/// negative rate is omitted, never sent as -0.0.
fn fps_wire(x: Option<f64>) -> Option<Value> {
    x.filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 10.0).round() / 10.0)
        .filter(|v| v.is_finite())
        .map(Value::from)
}

/// The heartbeat body (contract `#/$defs/heartbeat`, sent bare). Every key whose value is unknown is
/// absent, never `null` and never 0: `scoreStale` and `phaseChannel` until the page reports them,
/// each `Measured` field until an adapter measures it, and `exitReason` / `exitDetail` on every beat
/// but a `Stopped` one with an exit.
pub fn heartbeat_wire(report: &HealthReport, measured: &Measured) -> Value {
    heartbeat_wire_with(report, measured, &AiringBatch::default())
}

/// `heartbeat_wire`, carrying `airings` (R4 task SC1).
pub fn heartbeat_wire_with(report: &HealthReport, measured: &Measured, airings: &AiringBatch) -> Value {
    wire(report, measured, airings, &Scrubber::default(), InputKeys::Off)
}

/// `heartbeat_wire` with the camera's keys on (C2, S4; `RELAY_INPUT_BEAT`): `inputGiveUpReason`,
/// `inputGiveUpGen`, `inputReceivedFps` and `inputReceivedKbps`, and (C3, S5) `inputWithheldSpans`
/// and `inputQueueOverruns`, and (Task E) `inputWidth` with `inputHeight`, each when known.
pub fn heartbeat_wire_input(report: &HealthReport, measured: &Measured) -> Value {
    wire(
        report,
        measured,
        &AiringBatch::default(),
        &Scrubber::default(),
        InputKeys::On,
    )
}

/// Whether a beat carries the camera's keys (C2, S4). Off unless `RELAY_INPUT_BEAT` is `1`. Web declares
/// the keys (its task T44; vendored at 4c9e29760c), but its heartbeat is strict, so a beat carrying them
/// to a web that predates T44 is a 400 and the whole beat is lost: a host turns the flag on only when
/// its web declares them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputKeys {
    #[default]
    Off,
    On,
}

/// `heartbeat_wire`, with `exitDetail` scrubbed of the values `scrubber` knows before it is
/// redacted and capped (the cap comes last, so it never leaves a part of a value behind).
fn wire(
    report: &HealthReport,
    measured: &Measured,
    airings: &AiringBatch,
    scrubber: &Scrubber,
    input: InputKeys,
) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        m.insert(k.to_owned(), v);
    };
    put("state", state_wire(report.state).into());
    put(
        "programmePhase",
        programme_phase_wire(report.programme_phase).into(),
    );
    put("input", link_wire(report.input).into());
    put("output", link_wire(report.output).into());
    put("graphics", graphics_wire(report.graphics).into());
    put("inputKicks", int(u64::from(report.input_kicks)));
    put("inputKickAlert", report.input_kick_alert.into());
    put("pipelineRebuilds", int(report.pipeline_rebuilds));
    put("sinkSwaps", int(report.sink_swaps));
    put("droppedFrames", int(report.dropped_frames));
    put("rung", rung_wire(report.rung).into());
    if let Some(b) = report.score_stale {
        put("scoreStale", b.into());
    }
    if let Some(c) = report.phase_channel {
        put("phaseChannel", phase_channel_wire(c).into());
    }
    if let Some(v) = fps_wire(measured.fps) {
        put("fps", v);
    }
    if let Some(n) = measured.bitrate_kbps {
        put("bitrateKbps", n.into());
    }
    if let Some(n) = measured.egress_bytes {
        put("egressBytes", int(n));
    }
    if let Some(n) = measured.measured_latency_ms {
        put("measuredLatencyMs", int(n));
    }
    if let Some(v) = measurement(measured.encoder_speed) {
        put("encoderSpeed", v);
    }
    if let Some(v) = measurement(measured.cpu_pct) {
        put("cpuPct", v);
    }
    if let Some(n) = measured.mem_mb {
        put("memMb", int(n));
    }
    // R4 task SC1: the sponsor airings, only when the beat carries some (off, it never does). The
    // buffer's dropped total rides beside them, 0 included (a measured zero), and alone on a beat with
    // no line once it is above 0 (fix round 1, m2): a total for the process, and an upper bound. Web
    // refusing a beat that carried it alone shuts the buffer, and no later beat carries either key (PR
    // C final review, I1; `AiringBuffer::drop_refused`).
    if !airings.is_empty() {
        put("airings", airings.lines().iter().map(airing_wire).collect());
    }
    if !airings.carries_nothing() {
        put("airingsDropped", airings.dropped().into());
    }
    // C2 (S4): the camera's keys, only when on. The give-up's two keys go together; each measurement
    // is absent until measured, never 0.
    if input == InputKeys::On {
        if let Some(g) = report.input_give_up {
            put("inputGiveUpReason", give_up_wire(g.reason).into());
            put("inputGiveUpGen", int(g.gen));
        }
        if let Some(v) = fps_wire(measured.input_received_fps) {
            put("inputReceivedFps", v);
        }
        if let Some(n) = measured.input_received_kbps {
            put("inputReceivedKbps", int(n));
        }
        // C3 (S5 item 1): the camera's loss totals, under the same flag.
        if let Some(n) = measured.input_withheld_spans {
            put("inputWithheldSpans", int(n));
        }
        if let Some(n) = measured.input_queue_overruns {
            put("inputQueueOverruns", int(n));
        }
        // Task E: the camera's decoded picture size, as a pair or not at all.
        if let Some(p) = measured.input_picture.filter(picture_fits) {
            put("inputWidth", p.width.into());
            put("inputHeight", p.height.into());
        }
    }
    // The exit keys ride only a `stopped` beat (the contract's if/then; web answers 400 otherwise).
    if let (BeatState::Stopped, Some(exit)) = (report.state, &report.exit) {
        put("exitReason", exit_reason_wire(exit.reason).into());
        let detail: String = scrubber
            .scrub(exit.detail.as_ref().map_or("", ExitDetail::as_str))
            .chars()
            .take(EXIT_DETAIL_MAX_CHARS)
            .collect();
        if !detail.is_empty() {
            put("exitDetail", detail.into());
        }
    }
    Value::Object(m)
}

/// One airing as web's S8 reads it (`RelayAiring`, a union tagged by `kind`, strict): the page's
/// keys, `kind` first, `breakKind` null for a scene. The ids are sent as the page logged them (no
/// scrubber: web upserts on the moment id, and the page's ids hold no credential).
fn airing_wire(line: &AiringLine) -> Value {
    let mut m = Map::new();
    match line {
        AiringLine::Start(s) => {
            m.insert("kind".to_owned(), "start".into());
            m.insert("momentId".to_owned(), s.moment_id().into());
            m.insert("cardId".to_owned(), s.card_id().into());
            m.insert("style".to_owned(), style_word(s.style()).into());
            m.insert("source".to_owned(), source_word(s.source()).into());
            m.insert(
                "breakKind".to_owned(),
                s.break_kind().map_or(Value::Null, Value::from),
            );
            m.insert("at".to_owned(), s.at().into());
        }
        AiringLine::End(e) => {
            m.insert("kind".to_owned(), "end".into());
            m.insert("momentId".to_owned(), e.moment_id().into());
            m.insert("at".to_owned(), e.at().into());
            m.insert("cutShort".to_owned(), e.cut_short().into());
        }
    }
    Value::Object(m)
}

fn wrong_mode<T>() -> Result<T, FetchError> {
    Err(FetchError::Refused(Refusal::WrongMode))
}

fn str_at<'a>(v: &'a Value, key: &str) -> Result<&'a str, FetchError> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or(FetchError::Refused(Refusal::WrongMode))
}

fn u64_at(v: &Value, key: &str) -> Result<u64, FetchError> {
    v.get(key)
        .and_then(Value::as_u64)
        .ok_or(FetchError::Refused(Refusal::WrongMode))
}

/// The contract's `input.url` pattern, `^srt://[^\s/?#@]+:\d+$`: `srt://host:port` and nothing else.
fn is_bare_srt_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("srt://") else {
        return false;
    };
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    !host.is_empty()
        && !host
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '@'))
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
}

/// The `delay=` value in `overlayUrl`'s query, if it appears exactly once; `None` when it is absent or
/// repeated (the contract: "its `delay=` appears exactly once").
fn single_delay(overlay_url: &str) -> Option<&str> {
    let (_, query) = overlay_url.split_once('?')?;
    let mut found = query.split('&').filter_map(|kv| kv.strip_prefix("delay="));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// The two declared output profiles (ADR 0005; web's `relayOutputProfile`, R2004): the one list the
/// session parser and C12's wiring (CEF's frame rate) read.
pub const DECLARED_PROFILES: [OutputProfile; 2] = [OutputProfile::P720, OutputProfile::P1080];

/// The output must be one of the declared profiles, never improvised from the numbers.
fn declared_profile(o: &Value) -> Result<OutputProfile, FetchError> {
    let field = |k: &str| u64_at(o, k).and_then(|n| u32::try_from(n).or(wrong_mode()));
    let got = OutputProfile {
        width: field("width")?,
        height: field("height")?,
        fps: field("fps")?,
        video_kbps: field("videoKbps")?,
    };
    DECLARED_PROFILES
        .into_iter()
        .find(|p| *p == got)
        .ok_or(FetchError::Refused(Refusal::WrongMode))
}

/// A composed session from the GET's `data` (contract `#/$defs/session`), or `WrongMode`: the mode is
/// not `composed`, a composed key (`input`, `output`, `overlayUrl`, `heartbeatIntervalMs`) or a
/// required one (`sessionId`, `target`, `overlayDelayMs`) is absent or of the wrong type, the output is
/// not a declared profile, the input is not a bare SRT URL, the interval is 0, or `overlayUrl`'s
/// `delay=` is absent, repeated or different from `overlayDelayMs` (both authorities must be present
/// and agree; neither is defaulted from the other).
pub fn parse_session(v: &Value) -> Result<SessionConfig, FetchError> {
    if v.get("mode").and_then(Value::as_str) != Some("composed") {
        return wrong_mode();
    }
    let input = v.get("input").ok_or(FetchError::Refused(Refusal::WrongMode))?;
    if input.get("protocol").and_then(Value::as_str) != Some("srt") {
        return wrong_mode();
    }
    let input_url = str_at(input, "url")?;
    if !is_bare_srt_url(input_url) {
        return wrong_mode();
    }
    let target = v.get("target").ok_or(FetchError::Refused(Refusal::WrongMode))?;
    let output = declared_profile(v.get("output").ok_or(FetchError::Refused(Refusal::WrongMode))?)?;
    let heartbeat_interval_ms = u64_at(v, "heartbeatIntervalMs")?;
    if heartbeat_interval_ms == 0 {
        return wrong_mode();
    }
    let overlay_url = str_at(v, "overlayUrl")?;
    let overlay_delay_ms = u64_at(v, "overlayDelayMs")?;
    if single_delay(overlay_url) != Some(overlay_delay_ms.to_string().as_str()) {
        return wrong_mode();
    }
    let fixture_id = match v.get("fixtureId") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) => None,
        _ => return wrong_mode(),
    };
    Ok(SessionConfig {
        session_id: str_at(v, "sessionId")?.to_owned(),
        fixture_id,
        input: InputSpec {
            url: input_url.to_owned(),
            stream_id: str_at(input, "streamId")?.to_owned(),
            passphrase: str_at(input, "passphrase")?.to_owned(),
        },
        target: TargetSpec {
            url: str_at(target, "url")?.to_owned(),
            stream_key: str_at(target, "streamKey")?.to_owned(),
        },
        output,
        heartbeat_interval_ms,
        overlay_url: overlay_url.to_owned(),
        overlay_delay_ms,
    })
}

/// What a 200's body held.
/// A heartbeat reply's `data` (the contract's `heartbeatReply`), or `None` when its `desiredState` is
/// not one of the contract's words. Its `phoneLiveEdge` (Owed 108 fix (b)) is read tolerantly: only
/// a value the contract admits is a counter, and anything else (absent, null, a negative, a string,
/// a fraction) reads as none, so a bad counter never costs the beat.
pub fn parse_reply(data: &Value) -> Option<Reply> {
    let desired = match data.get("desiredState").and_then(Value::as_str) {
        Some("live") => Desired::Live,
        Some("ending") => Desired::Ending,
        _ => return None,
    };
    Some(Reply {
        desired,
        phone_live_edge: data.get("phoneLiveEdge").and_then(live_edge),
    })
}

/// The contract's integer in [0, 2^53 − 1]: JSON Schema's integer is a number whose fraction is
/// zero, so `5.0` reads as 5, as web's validator would admit it.
fn live_edge(v: &Value) -> Option<u64> {
    let n = match v.as_u64() {
        Some(n) => n,
        None => {
            let f = v.as_f64()?;
            if f.fract() != 0.0 || !(0.0..=JSON_MAX_SAFE_INTEGER as f64).contains(&f) {
                return None;
            }
            f as u64
        }
    };
    (n <= JSON_MAX_SAFE_INTEGER).then_some(n)
}

enum Body {
    /// The `data` of the house envelope `{ "ok": true, "data": … }` (F-006).
    Data(Value),
    /// JSON, but not that envelope: web's answer, in a shape that is not ours.
    NotEnvelope,
    /// Not JSON at all (empty, cut mid-document or mid-transfer, a page from something in between):
    /// not web's answer.
    NotJson,
}

fn body_of(text: &str) -> Body {
    let Ok(mut doc) = serde_json::from_str::<Value>(text) else {
        return Body::NotJson;
    };
    if doc.get("ok") != Some(&Value::Bool(true)) {
        return Body::NotEnvelope;
    }
    match doc.get_mut("data") {
        Some(data) => Body::Data(data.take()),
        None => Body::NotEnvelope,
    }
}

/// A reply's status and, for a 200, its body read to at most `MAX_REPLY_BYTES` (a body cut
/// mid-transfer reads as empty). A transport failure is ureq's text, never a body; the plane scrubs
/// it before it leaves (ureq's header check prints the header line, `Authorization` included).
fn exchange(result: Result<ureq::Response, ureq::Error>) -> Result<(u16, String), String> {
    let resp = match result {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Ok((code, String::new())),
        Err(e) => return Err(e.to_string()),
    };
    let code = resp.status();
    let mut body = String::new();
    if code == 200
        && resp
            .into_reader()
            .take(MAX_REPLY_BYTES)
            .read_to_string(&mut body)
            .is_err()
    {
        body.clear();
    }
    Ok((code, body))
}

/// The HTTP control plane: one agent, `APP_URL`, the session id and the job token (C12 reads both
/// from env, never argv; AGENTS.md §7), and the `Scrubber` that masks every credential it knows from
/// every error text and from `exitDetail`. Its `final_lane` (C08 review round 1) has an agent of its
/// own and SHARES the scrubber, so what this plane learns from a fetch is masked on the lane too; the
/// lock is held only while a text is scrubbed or a credential learned, never across a call.
pub struct HttpControlPlane {
    agent: ureq::Agent,
    session_url: String,
    heartbeat_url: String,
    session_id: String,
    token: String,
    timeout_ms: u64,
    scrubber: Arc<Mutex<Scrubber>>,
    /// Whether each beat carries the camera's keys (C2, S4; `with_input_keys`).
    input: InputKeys,
}

/// The scrubber, its lock recovered if a scrub ever panicked: a poisoned lock must not stop a beat.
fn locked(m: &Mutex<Scrubber>) -> MutexGuard<'_, Scrubber> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An agent bounded as C07 ruled. Each plane instance has its own (C08 review round 1).
fn agent(timeout_ms: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(timeout_ms))
        // ureq's own connect timeout (30 s) takes precedence over `.timeout()`, and a connect never
        // reads the overall deadline (C07 review I1): bound it here. DNS stays unbounded in ureq 2
        // (Owed 28), so C08's flush keeps its own clock.
        .timeout_connect(Duration::from_millis(timeout_ms.min(FINAL_BEAT_TIMEOUT_MS)))
        // ureq never retries a POST on a stale pooled connection, so a reused one the server had
        // closed would lose that beat, the final one included (C07 review M4): pool nothing.
        .max_idle_connections(0)
        // Web never redirects (R8). A followed redirect would take the call somewhere APP_URL does
        // not name, so a 3xx is a status like any other.
        .redirects(0)
        .build()
}

impl fmt::Debug for HttpControlPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpControlPlane")
            .field("origin", &redacted_origin(&self.session_url))
            .field("session_id", &self.session_id)
            .field("token", &"****")
            .field("timeout_ms", &self.timeout_ms)
            .field("scrubber", &*locked(&self.scrubber))
            .finish_non_exhaustive()
    }
}

/// Why `HttpControlPlane::new` refused its configuration. Neither variant carries a value: the
/// token is never part of a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneConfigError {
    /// The job token holds a byte outside visible ASCII (0x21..=0x7E): a CR, LF, DEL, a space or a
    /// non-ASCII byte. ureq's header check would print the whole `Authorization` line in its error
    /// (C07 review I2), and no bearer token holds one (RFC 6750 `b64token`).
    TokenNotVisibleAscii,
    /// A 0 ms timeout fails every call forever (C07 review M2).
    ZeroTimeout,
    /// The job token is empty: an unset secret read as `""`. A misconfigured Machine, refused like
    /// a bad token (the coordinator, 2026-10-19).
    EmptyToken,
}

impl fmt::Display for PlaneConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TokenNotVisibleAscii => "the job token holds a byte outside visible ASCII",
            Self::ZeroTimeout => "the control plane's timeout is 0 ms",
            Self::EmptyToken => "the job token is empty",
        })
    }
}

impl std::error::Error for PlaneConfigError {}

impl HttpControlPlane {
    /// `timeout_ms` bounds every request, connect to last byte; the connect phase and the final beat
    /// are bounded by the smaller of it and `FINAL_BEAT_TIMEOUT_MS`. Refuses an empty token, a token
    /// outside visible ASCII and a 0 ms timeout.
    pub fn new(
        app_url: &str,
        session_id: &str,
        job_token: String,
        timeout_ms: u64,
    ) -> Result<Self, PlaneConfigError> {
        if job_token.is_empty() {
            return Err(PlaneConfigError::EmptyToken);
        }
        if !job_token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(PlaneConfigError::TokenNotVisibleAscii);
        }
        if timeout_ms == 0 {
            return Err(PlaneConfigError::ZeroTimeout);
        }
        Ok(Self::build(app_url, session_id, job_token, timeout_ms))
    }

    /// The plane, unchecked (`new` checks first; the inline tests build past it).
    fn build(app_url: &str, session_id: &str, job_token: String, timeout_ms: u64) -> Self {
        let base = app_url.trim_end_matches('/');
        let session_url = format!("{base}/api/internal/relay/sessions/{session_id}");
        let mut scrubber = Scrubber::default();
        scrubber.add(&job_token);
        Self {
            agent: agent(timeout_ms),
            heartbeat_url: format!("{session_url}/heartbeat"),
            session_url,
            session_id: session_id.to_owned(),
            token: job_token,
            timeout_ms,
            scrubber: Arc::new(Mutex::new(scrubber)),
            input: InputKeys::Off,
        }
    }

    /// Whether each beat, the final lane's included, carries the camera's keys (C2, S4;
    /// `RELAY_INPUT_BEAT`). Off by default.
    pub fn with_input_keys(mut self, input: InputKeys) -> Self {
        self.input = input;
        self
    }

    /// Learns a fetched session's four credentials, so every later text is scrubbed of them: the
    /// session's own list (`Scrubber::add_session`, which C12's binary scrubber shares, so the two
    /// cannot drift), and the reply's `pageToken` as sent.
    fn learn(&mut self, session: &SessionConfig, data: &Value) {
        let mut scrubber = locked(&self.scrubber);
        scrubber.add_session(session);
        if let Some(t) = data.get("pageToken").and_then(Value::as_str) {
            scrubber.add(t);
        }
    }

    fn transient(&self, text: &str) -> FetchError {
        FetchError::Transient(locked(&self.scrubber).scrub(text))
    }

    fn transport(&self, text: &str) -> HeartbeatError {
        HeartbeatError::Transport(locked(&self.scrubber).scrub(text))
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// R4 task SC2: the uploader for web's frame endpoint (S9), sharing this plane's token and
    /// scrubber (what a fetch learned is masked in its errors too) with an agent of its own, bounded by
    /// `FRAME_UPLOAD_TIMEOUT_MS` and built as `agent` builds every agent here: an upload never waits on
    /// a beat's connection, nor a beat on an upload's.
    pub fn frame_upload(&self) -> HttpFrameUpload {
        HttpFrameUpload {
            agent: agent(FRAME_UPLOAD_TIMEOUT_MS),
            session_url: self.session_url.clone(),
            token: self.token.clone(),
            scrubber: Arc::clone(&self.scrubber),
        }
    }
}

/// `text` as one URL path segment: every byte but RFC 3986's unreserved (`A-Z a-z 0-9 - . _ ~`)
/// percent-encoded, upper-case hex, so `:` and `/` in a moment id (`12:sponsor.over_end`) cannot end
/// the segment, and web reads the id back by decoding it (S9's `[momentId]`). The dot-segments are
/// refused before this (`domain::frame_grab::is_path_segment`): no encoding keeps them in place, since
/// a URL parser resolves `%2e` as `.` (WHATWG URL).
pub fn path_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// R4 task SC2: one POST of a frame to web's frame endpoint (task S9:
/// `POST /api/internal/relay/sessions/{sid}/airings/{momentId}/frame`, the JPEG as the body,
/// `Content-Type: image/jpeg`, the job token as the bearer, as the heartbeat sends it). A 2xx is
/// stored (S9 answers 204), a 410 is the session gone, a 5xx or no answer failed, and any other status
/// refused. S9's 4xx are a token it refuses, another session's included, 401 (the heartbeat's own); an
/// unknown session 404; a moment id outside web's grammar 400; a body past its bound 413; and one that
/// is not a JPEG 415. Every error text is scrubbed of what the plane knows (the token and the
/// session's credentials).
pub struct HttpFrameUpload {
    agent: ureq::Agent,
    session_url: String,
    token: String,
    scrubber: Arc<Mutex<Scrubber>>,
}

impl fmt::Debug for HttpFrameUpload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFrameUpload")
            .field("origin", &redacted_origin(&self.session_url))
            .field("token", &"****")
            .finish_non_exhaustive()
    }
}

impl HttpFrameUpload {
    /// Where `moment_id`'s frame goes.
    pub fn frame_url(&self, moment_id: &str) -> String {
        format!("{}/airings/{}/frame", self.session_url, path_segment(moment_id))
    }

    fn failed(&self, text: &str) -> FrameUploadError {
        FrameUploadError::Failed(locked(&self.scrubber).scrub(text))
    }
}

impl FrameUpload for HttpFrameUpload {
    fn post_frame(&mut self, moment_id: &str, jpeg: &[u8]) -> Result<(), FrameUploadError> {
        if !is_path_segment(moment_id) {
            return Err(FrameUploadError::Unaddressable);
        }
        let sent = self
            .agent
            .post(&self.frame_url(moment_id))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Content-Type", "image/jpeg")
            .send_bytes(jpeg);
        let (code, _) = exchange(sent).map_err(|e| self.failed(&format!("frame transport: {e}")))?;
        match code {
            200..=299 => Ok(()),
            410 => Err(FrameUploadError::Gone),
            500..=599 => Err(self.failed(&format!("frame refused: status {code}"))),
            other => Err(FrameUploadError::Refused(other)),
        }
    }
}

impl ControlPlane for HttpControlPlane {
    fn final_lane(&self) -> Box<dyn ControlPlane> {
        Box::new(Self {
            agent: agent(self.timeout_ms),
            session_url: self.session_url.clone(),
            heartbeat_url: self.heartbeat_url.clone(),
            session_id: self.session_id.clone(),
            token: self.token.clone(),
            timeout_ms: self.timeout_ms,
            scrubber: Arc::clone(&self.scrubber),
            input: self.input,
        })
    }

    fn fetch_session(&mut self) -> Result<SessionConfig, FetchError> {
        let sent = self
            .agent
            .get(&self.session_url)
            .set("Authorization", &self.bearer())
            .call();
        let (code, body) = exchange(sent).map_err(|e| self.transient(&format!("fetch transport: {e}")))?;
        match code {
            200 => {}
            401 => return Err(FetchError::Refused(Refusal::Unauthorized)),
            404 => return Err(FetchError::Refused(Refusal::NotFound)),
            410 => return Err(FetchError::Refused(Refusal::Gone)),
            other => return Err(self.transient(&format!("fetch refused: status {other}"))),
        }
        let data = match body_of(&body) {
            Body::Data(data) => data,
            Body::NotEnvelope => return wrong_mode(),
            Body::NotJson => return Err(self.transient("fetch reply: not JSON")),
        };
        let session = parse_session(&data)?;
        // Web answered for another session (C07 review M3): not ours. A UUID compares in any case.
        if !session.session_id.eq_ignore_ascii_case(&self.session_id) {
            return wrong_mode();
        }
        self.learn(&session, &data);
        Ok(session)
    }

    fn heartbeat_with(
        &mut self,
        report: &HealthReport,
        measured: &Measured,
        airings: &AiringBatch,
    ) -> Result<Reply, HeartbeatError> {
        let mut req = self
            .agent
            .post(&self.heartbeat_url)
            .set("Authorization", &self.bearer());
        if report.exit.is_some() {
            // The final beat: one attempt, never delaying `Exit` past its bound (Owed 28).
            req = req.timeout(Duration::from_millis(self.timeout_ms.min(FINAL_BEAT_TIMEOUT_MS)));
        }
        let body = wire(report, measured, airings, &locked(&self.scrubber), self.input);
        let sent = req.send_json(body);
        let (code, body) =
            exchange(sent).map_err(|e| self.transport(&format!("heartbeat transport: {e}")))?;
        match code {
            200 => {}
            410 => return Err(HeartbeatError::Gone),
            // Web refused the body: sent again, it is refused again (fix round 1, I2).
            400 | 422 => return Err(HeartbeatError::Refused(code)),
            other => return Err(self.transport(&format!("heartbeat refused: status {other}"))),
        }
        let reply = match body_of(&body) {
            Body::Data(d) => parse_reply(&d),
            Body::NotEnvelope | Body::NotJson => None,
        };
        reply.ok_or_else(|| self.transport("heartbeat reply: not a heartbeatReply"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::config::Thresholds;
    use domain::supervisor::{Event, Supervisor};

    /// C07 review I1: ureq's connect timeout (30 s by default) takes precedence over `.timeout()`, so
    /// the agent sets its own, capped at the final beat's bound: no call, the final beat included,
    /// waits past it on a connect. ureq's `Agent` `Debug` prints both settings and its pool, which is
    /// empty (M4). Hermetic: no socket is opened.
    #[test]
    fn the_agent_bounds_connect_and_pools_nothing() {
        let mut checked = 0;
        for (timeout_ms, connect_ms) in [(8_000, 2_000), (2_000, 2_000), (600, 600)] {
            let p = HttpControlPlane::new("http://127.0.0.1:9", "sid", "T".into(), timeout_ms).unwrap();
            let dbg = format!("{:?}", p.agent);
            let connect = format!("timeout_connect: Some({:?})", Duration::from_millis(connect_ms));
            let overall = format!("timeout: Some({:?})", Duration::from_millis(timeout_ms));
            assert!(dbg.contains(&connect), "{timeout_ms}: want {connect} in {dbg}");
            assert!(dbg.contains(&overall), "{timeout_ms}: want {overall} in {dbg}");
            assert!(dbg.contains("max_idle: 0,"), "{timeout_ms}: a pool in {dbg}");
            checked += 1;
        }
        assert_eq!(checked, 3);
    }

    /// C07 review I2, the second guard on its own: built past the constructor's check, a token with a
    /// CR reaches ureq's header error, which prints the whole header line; the plane scrubs the token
    /// by value from it.
    #[test]
    fn a_header_error_is_scrubbed_of_the_token_past_the_constructor() {
        let token = "PLANTED-INLINE-TOKEN\r";
        let mut p = HttpControlPlane::build("http://127.0.0.1:9", "sid", token.to_owned(), 1_000);
        let report = Supervisor::new(Thresholds::default())
            .decide(Event::Tick, 0)
            .next
            .health(0);
        let texts = [
            format!("{:?}", p.fetch_session()),
            format!("{:?}", p.heartbeat(&report, &Measured::default())),
        ];
        for text in &texts {
            assert!(!text.contains("PLANTED-INLINE"), "{text}");
            assert!(text.contains("Bearer ****"), "the header error, masked: {text}");
        }
        assert_eq!(texts.len(), 2);
    }

    /// C08 confirm pass (the reviewer's L5): a thread that panicked while holding the scrubber's lock
    /// poisons it, and the plane recovers the lock rather than panic on it. The plane, and the final
    /// lane that shares the lock, still scrub the job token from an error text, and `Debug` still
    /// prints. Hermetic: the URL names a port nothing listens on, and carries the token in its path so
    /// ureq's own error text names it.
    #[test]
    fn a_poisoned_scrubber_lock_still_scrubs_and_never_panics() {
        const TOKEN: &str = "PLANTED-POISONED-LOCK-TOKEN";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/{TOKEN}", listener.local_addr().unwrap());
        drop(listener);
        let p = HttpControlPlane::build(&url, "sid", TOKEN.to_owned(), 1_000);
        let mut lane = p.final_lane();
        let shared = Arc::clone(&p.scrubber);
        let poisoner = std::thread::spawn(move || {
            let _held = shared.lock().unwrap();
            panic!("planted: a panic while the scrubber's lock is held");
        });
        assert!(poisoner.join().is_err(), "the planted panic ran");
        assert!(p.scrubber.is_poisoned(), "the lock is poisoned");
        let mut checked = 0;
        let HeartbeatError::Transport(text) = p.transport(&format!("refused at {TOKEN}")) else {
            panic!("a transport error");
        };
        assert_eq!(text, "refused at ****");
        checked += 1;
        let beat = Supervisor::new(Thresholds::default())
            .decide(Event::Tick, 0)
            .next
            .health(0);
        let text = match lane.heartbeat(&beat, &Measured::default()) {
            Err(HeartbeatError::Transport(t)) => t,
            other => panic!("nothing listens: {other:?}"),
        };
        assert!(!text.contains("PLANTED"), "{text}");
        assert!(text.contains("****"), "the URL was in the error, masked: {text}");
        checked += 1;
        let dbg = format!("{p:?}");
        assert!(dbg.contains("Scrubber { values: "), "{dbg}");
        assert!(!dbg.contains("PLANTED"), "{dbg}");
        checked += 1;
        eprintln!("scrubs through a poisoned lock: {checked}");
        assert_eq!(checked, 3);
    }
}
