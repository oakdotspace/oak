//! Live progress for marks: what `oak mark follow` reports while a check or
//! deploy runs, and `oak mark watch`, which follows it from anywhere.
//!
//! A script marks its steps by printing a line `::step <name>` (stdout or
//! stderr). While it runs, the follower replaces the mark's log at the commit
//! every few seconds and at each step change with a headline such as
//! `checking 3f2a8b1c: nextest, 6m of ~13m`, the steps with their times, and
//! the last lines of output. The estimates come from the last run of the same
//! kind that passed, kept in the follower's state file. The log also
//! carries the same facts as data (`progress`), which the server keeps in
//! memory for the mark's page and `oak mark watch`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oak_core::{OakError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::access::RepoTarget;
use super::mark::send;
use super::mark_log::{post_log_with_timeout, LogArgs};
use crate::output;

/// What a script prints to start a step.
pub const STEP_PREFIX: &str = "::step ";
/// How many lines of output a progress report carries, from the end.
const TAIL_LINES: usize = 200;
/// The longest line a progress report keeps, in characters.
const LINE_MAX_CHARS: usize = 400;
/// How often a running script's report is replaced while its output moves.
pub const REPORT_EVERY: Duration = Duration::from_secs(5);
/// How often it's replaced when nothing moved (the elapsed time still does).
const QUIET_REPORT_EVERY: Duration = Duration::from_secs(30);
/// A progress report gives up sooner than other requests: the next one
/// carries the same news.
const PROGRESS_TIMEOUT: Duration = Duration::from_secs(20);

/// How long one step took.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepTime {
    pub name: String,
    pub seconds: u64,
}

/// How long a whole run took, and each of its steps: the estimates for the
/// next run of the same kind.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunTimes {
    pub seconds: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<StepTime>,
}

impl RunTimes {
    fn step(&self, name: &str) -> Option<u64> {
        self.steps
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.seconds)
    }
}

/// The step a line starts, if it is a `::step <name>` line.
pub fn step_name(line: &str) -> Option<&str> {
    let name = line
        .trim_end_matches(['\r', '\n'])
        .strip_prefix(STEP_PREFIX)?
        .trim();
    (!name.is_empty() && name.chars().count() <= 64).then_some(name)
}

/// `45s`, `6m`, `1h 5m`: the headline's rough times.
pub fn rough(seconds: u64) -> String {
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

/// `45s`, `6m 2s`, `1h 5m`: a step's time.
pub fn exact(seconds: u64) -> String {
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

struct StepRun {
    name: String,
    started: Instant,
    seconds: Option<u64>,
}

/// A run in progress: its steps and the end of its output.
pub struct Progress {
    kind: &'static str,
    started: Instant,
    started_at: chrono::DateTime<chrono::Utc>,
    steps: Vec<StepRun>,
    lines: VecDeque<String>,
    estimate: Option<RunTimes>,
    /// Output arrived since the last report.
    moved: bool,
    /// A step started since the last report.
    stepped: bool,
}

impl Progress {
    /// `kind` is `check` or `deploy`; `estimate` the last passing run's times.
    pub fn new(kind: &'static str, estimate: Option<RunTimes>) -> Self {
        Progress {
            kind,
            started: Instant::now(),
            started_at: chrono::Utc::now(),
            steps: Vec::new(),
            lines: VecDeque::new(),
            estimate: estimate.filter(|e| e.seconds > 0),
            moved: false,
            stepped: false,
        }
    }

    /// End the current step, if one is running.
    pub fn end_step(&mut self) {
        if let Some(last) = self.steps.last_mut() {
            if last.seconds.is_none() {
                last.seconds = Some(last.started.elapsed().as_secs());
            }
        }
    }

    /// Start step `name`, ending the one before.
    pub fn begin_step(&mut self, name: &str) {
        self.end_step();
        self.steps.push(StepRun {
            name: name.to_string(),
            started: Instant::now(),
            seconds: None,
        });
        self.stepped = true;
    }

    /// One line of output; `true` when it started a step.
    pub fn line(&mut self, text: &str) -> bool {
        let text = text.trim_end_matches(['\r', '\n']);
        let stepped = match step_name(text) {
            Some(name) => {
                let name = name.to_string();
                self.begin_step(&name);
                true
            }
            None => false,
        };
        let kept: String = text.chars().take(LINE_MAX_CHARS).collect();
        self.lines.push_back(kept);
        while self.lines.len() > TAIL_LINES {
            self.lines.pop_front();
        }
        self.moved = true;
        stepped
    }

    fn current(&self) -> Option<&StepRun> {
        self.steps.last().filter(|s| s.seconds.is_none())
    }

    fn step_seconds(s: &StepRun) -> u64 {
        s.seconds.unwrap_or_else(|| s.started.elapsed().as_secs())
    }

    /// The times of this run, for the next run's estimates.
    pub fn times(&self) -> RunTimes {
        RunTimes {
            seconds: self.started.elapsed().as_secs(),
            steps: self
                .steps
                .iter()
                .map(|s| StepTime {
                    name: s.name.clone(),
                    seconds: Self::step_seconds(s),
                })
                .collect(),
        }
    }

    /// The headline: `<label>: <step>, <elapsed> of ~<estimate>`.
    pub fn headline(&self, label: &str) -> String {
        let elapsed = rough(self.started.elapsed().as_secs());
        let of = self
            .estimate
            .as_ref()
            .map(|e| format!(" of ~{}", rough(e.seconds)))
            .unwrap_or_default();
        match self.current() {
            Some(step) => format!("{label}: {}, {elapsed}{of}", step.name),
            None => format!("{label}: {elapsed}{of}"),
        }
    }

    /// The report's body while it runs: the headline, a line per step, then
    /// the end of the output, each part after a blank line. The server reads
    /// it back by that shape (one line per entry of `progress.steps`).
    pub fn body(&self, label: &str) -> String {
        let width = self
            .steps
            .iter()
            .map(|s| s.name.chars().count())
            .max()
            .unwrap_or(0);
        let steps: Vec<String> = self
            .steps
            .iter()
            .map(|s| {
                let secs = Self::step_seconds(s);
                let est = self.estimate.as_ref().and_then(|e| e.step(&s.name));
                if s.seconds.is_none() {
                    let est = est.map(|e| format!(", ~{}", exact(e))).unwrap_or_default();
                    format!("{:<width$}  {} so far{est}", s.name, exact(secs))
                } else {
                    format!("{:<width$}  {}", s.name, exact(secs))
                }
            })
            .collect();
        let mut parts = vec![self.headline(label)];
        if !steps.is_empty() {
            parts.push(steps.join("\n"));
        }
        let log: Vec<&str> = self.lines.iter().map(String::as_str).collect();
        let log = log.join("\n");
        if !log.trim().is_empty() {
            parts.push(log);
        }
        parts.join("\n\n")
    }

    /// The same facts as data: the report's `progress` field.
    pub fn wire(&self, state: &str) -> Value {
        let current = self.current().map(|s| s.name.clone());
        let steps: Vec<Value> = self
            .steps
            .iter()
            .map(|s| {
                let mut v = json!({ "name": s.name, "seconds": Self::step_seconds(s) });
                if let Some(e) = self.estimate.as_ref().and_then(|e| e.step(&s.name)) {
                    v["estimate_seconds"] = json!(e);
                }
                if s.seconds.is_none() {
                    v["current"] = json!(true);
                }
                v
            })
            .collect();
        let mut v = json!({
            "kind": self.kind,
            "state": state,
            "started_at": self.started_at.to_rfc3339(),
            "elapsed_seconds": self.started.elapsed().as_secs(),
            "steps": steps,
        });
        if let Some(step) = current {
            v["step"] = json!(step);
        }
        if let Some(e) = &self.estimate {
            v["estimate_seconds"] = json!(e.seconds);
        }
        v
    }

    /// Whether a report is due, given when the last one went: at each step
    /// change, every [`REPORT_EVERY`] while output moves, and every
    /// [`QUIET_REPORT_EVERY`] regardless. Clears what it looked at.
    fn due(&mut self, since_last: Duration) -> bool {
        let due = self.stepped
            || (self.moved && since_last >= REPORT_EVERY)
            || since_last >= QUIET_REPORT_EVERY;
        if due {
            self.stepped = false;
            self.moved = false;
        }
        due
    }
}

/// A run's progress, shared by the threads reading the script's output and
/// the task reporting it.
#[derive(Clone)]
pub struct Live {
    pub progress: Arc<Mutex<Progress>>,
    wake: Arc<tokio::sync::Notify>,
}

impl Live {
    pub fn new(kind: &'static str, estimate: Option<RunTimes>) -> Self {
        Live {
            progress: Arc::new(Mutex::new(Progress::new(kind, estimate))),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut Progress) -> T) -> T {
        let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut p)
    }

    pub fn begin_step(&self, name: &str) {
        self.with(|p| p.begin_step(name));
        self.wake.notify_one();
    }

    pub fn end_step(&self) {
        self.with(Progress::end_step);
    }

    /// A line of the script's output (from either stream).
    pub fn line(&self, text: &str) {
        if self.with(|p| p.line(text)) {
            self.wake.notify_one();
        }
    }
}

/// Splits a stream into lines for [`Live::line`], holding a partial line
/// until its end arrives.
#[derive(Default)]
pub struct LineSplitter {
    partial: Vec<u8>,
}

impl LineSplitter {
    pub fn push(&mut self, chunk: &[u8], live: &Live) {
        for &b in chunk {
            if b == b'\n' {
                live.line(&String::from_utf8_lossy(&self.partial));
                self.partial.clear();
            } else if self.partial.len() < 64 * 1024 {
                self.partial.push(b);
            }
        }
    }

    pub fn finish(&mut self, live: &Live) {
        if !self.partial.is_empty() {
            live.line(&String::from_utf8_lossy(&self.partial));
            self.partial.clear();
        }
    }
}

/// Files a running script's progress report until stopped.
pub struct Reporter {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Reporter {
    /// Start writing `live` as `mark`'s log at `commit` (with `move_id`),
    /// its headline starting with `label` (`checking 3f2a8b1c`).
    pub fn start(
        target: RepoTarget,
        commit: String,
        mark: String,
        move_id: Option<i64>,
        label: String,
        live: Live,
    ) -> Self {
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let mut last: Option<Instant> = None;
            let mut warned = false;
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    _ = live.wake.notified() => {}
                    _ = tokio::time::sleep(REPORT_EVERY) => {}
                }
                let since = last.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
                let Some((body, wire)) =
                    live.with(|p| p.due(since).then(|| (p.body(&label), p.wire("running"))))
                else {
                    continue;
                };
                last = Some(Instant::now());
                let args = LogArgs {
                    commit: commit.clone(),
                    mark: mark.clone(),
                    body,
                    url: None,
                    move_id,
                    progress: Some(wire),
                };
                if let Err(e) = post_log_with_timeout(&target, &args, PROGRESS_TIMEOUT).await {
                    if !warned {
                        output::warning(&format!("couldn't write the mark log (progress): {e}"));
                        warned = true;
                    }
                }
            }
        });
        Reporter {
            stop: Some(stop),
            handle: Some(handle),
        }
    }

    /// Stop, and wait for a report in flight, so nothing lands after the
    /// final report.
    pub async fn stop(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
    }
}

// ---------------------------------------------------------------------------
// oak mark watch
// ---------------------------------------------------------------------------

/// A step of the run `…/now` describes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NowStep {
    pub name: String,
    #[serde(default)]
    pub seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub current: bool,
}

/// The mark's current (or last) run, as `…/now` describes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NowRun {
    /// `check`, `deploy` or `activate`.
    #[serde(default)]
    pub kind: String,
    /// `running`, `passed`, `failed` or `live`.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_id: Option<i64>,
    #[serde(default)]
    pub headline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<NowStep>,
    #[serde(default)]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_seconds: Option<u64>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

impl NowRun {
    pub fn running(&self) -> bool {
        self.state == "running"
    }
    /// The same run, whatever its state now. A check's move id appears only
    /// in its final report (the move it made), so a missing one matches.
    fn same(&self, other: &NowRun) -> bool {
        self.commit == other.commit
            && self.kind == other.kind
            && (self.move_id.is_none() || other.move_id.is_none() || self.move_id == other.move_id)
    }
}

/// Why a change at main's head isn't being checked.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NowWaiting {
    /// `offline`, `queued` or `pending`.
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<String>,
}

/// The mark's follower, as the server last saw it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NowFollower {
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub seen_at: String,
    #[serde(default)]
    pub doing: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// `GET …/marks/:mark/now`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NowWire {
    #[serde(default)]
    pub mark: String,
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub run: Option<NowRun>,
    #[serde(default)]
    pub follower: Option<NowFollower>,
    #[serde(default)]
    pub waiting: Option<NowWaiting>,
    #[serde(default)]
    pub timed_out: bool,
}

/// The lines of `now` that weren't at the end of `before`: what a log tail
/// gained since it was last read.
pub fn new_lines<'a>(before: &[String], now: &'a [String]) -> &'a [String] {
    // The longest end of `before` that `now` starts with.
    let most = before.len().min(now.len());
    for k in (1..=most).rev() {
        if before[before.len() - k..] == now[..k] {
            return &now[k..];
        }
    }
    now
}

fn short8(hash: &str) -> &str {
    &hash[..hash.len().min(8)]
}

/// What `oak mark watch` was asked to do.
#[derive(Debug, Clone)]
pub struct WatchArgs {
    pub mark: String,
    pub log: bool,
    /// Give up after this many seconds (0: never).
    pub timeout: u64,
    /// Seconds each request waits (tests shorten it).
    pub wait_seconds: u64,
}

/// One thing `oak mark watch` saw.
fn event(json: bool, value: Value, text: &str) {
    if json {
        output::diagnostic(&value.to_string());
    } else if !text.is_empty() {
        output::print_line(text);
    }
}

/// `oak mark watch MARK`: follow the mark's current run (or, when none is
/// running, the next one) until it ends. Exit 0 when it passed or went live,
/// 1 when it failed or `--timeout` passed.
pub async fn watch(target: RepoTarget, args: WatchArgs, json: bool) -> Result<()> {
    let mark = args.mark.trim().to_string();
    let started = Instant::now();
    let mut version = 0u64;
    let mut following: Option<NowRun> = None;
    let mut first = true;
    let mut last_step: Option<String> = None;
    let mut last_waiting: Option<String> = None;
    let mut log_lines: Vec<String> = Vec::new();
    let mut backoff = Duration::from_secs(2);
    loop {
        if args.timeout > 0 && started.elapsed() >= Duration::from_secs(args.timeout) {
            return finish_watch(&target, &mark, "timeout", following.as_ref(), json);
        }
        let mut wait = args.wait_seconds;
        if args.timeout > 0 {
            let left = args.timeout.saturating_sub(started.elapsed().as_secs());
            wait = wait.min(left.max(1));
        }
        let url = format!(
            "{}?after={version}&timeout={wait}{}",
            target.url(&format!(
                "marks/{}/now",
                oak_core::urlencoding::encode(&mark)
            )),
            if args.log { "&log=true" } else { "" }
        );
        let answer = send(
            &target,
            target.request(reqwest::Method::GET, url, Duration::from_secs(wait + 30)),
        )
        .await;
        let now: NowWire = match answer.and_then(|v| {
            serde_json::from_value(v)
                .map_err(|e| OakError::Server(format!("unreadable answer from the server: {e}")))
        }) {
            Ok(n) => {
                backoff = Duration::from_secs(2);
                n
            }
            // The network: try again. Anything the server said: stop.
            Err(e @ OakError::Http(_)) => {
                output::warning(&format!("watching {mark}: {e}; retrying"));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
            Err(e) => return Err(e),
        };
        version = now.version;

        // A run already over when we started isn't the one to wait for.
        let run = now.run.clone();
        if following.is_none() {
            match &run {
                Some(r) if r.running() => {
                    following = Some(r.clone());
                    event(
                        json,
                        json!({"event": "started", "mark": mark, "run": r}),
                        &r.headline,
                    );
                    last_step = r.step.clone();
                }
                Some(r) if first => {
                    event(
                        json,
                        json!({"event": "last", "mark": mark, "run": r}),
                        &format!("{mark}: last run {}; waiting for the next", r.headline),
                    );
                }
                _ => {}
            }
        } else if let (Some(f), Some(r)) = (&following, &run) {
            if !f.same(r) && r.running() {
                // Another run took over (the deploy after a passing check).
                following = Some(r.clone());
                event(
                    json,
                    json!({"event": "started", "mark": mark, "run": r}),
                    &r.headline,
                );
                last_step = r.step.clone();
                log_lines.clear();
            }
        }
        first = false;

        let waiting = now.waiting.as_ref().map(|w| w.text.clone());
        if waiting != last_waiting {
            if let Some(w) = &now.waiting {
                event(
                    json,
                    json!({"event": "waiting", "mark": mark, "waiting": w}),
                    &format!("{mark}: {}", w.text),
                );
            }
            last_waiting = waiting;
        }

        let (Some(f), Some(r)) = (following.clone(), run) else {
            continue;
        };
        if !f.same(&r) {
            continue;
        }
        if r.step != last_step {
            if let Some(step) = &r.step {
                event(
                    json,
                    json!({"event": "step", "mark": mark, "step": step, "run": r}),
                    &r.headline,
                );
            }
            last_step = r.step.clone();
        }
        if args.log {
            if let Some(log) = &r.log {
                let lines: Vec<String> = log.lines().map(str::to_string).collect();
                let fresh = new_lines(&log_lines, &lines);
                if !fresh.is_empty() {
                    if json {
                        event(
                            true,
                            json!({"event": "log", "mark": mark, "lines": fresh}),
                            "",
                        );
                    } else {
                        for l in fresh {
                            output::print_line(l);
                        }
                    }
                }
                log_lines = lines;
            }
        }
        if !r.running() {
            let result = r.state.clone();
            return finish_watch(&target, &mark, &result, Some(&r), json);
        }
        following = Some(r);
    }
}

fn finish_watch(
    target: &RepoTarget,
    mark: &str,
    result: &str,
    run: Option<&NowRun>,
    json: bool,
) -> Result<()> {
    let ok = matches!(result, "passed" | "live");
    if !ok {
        output::set_exit_status(oak_core::ExitCode::Failure.code());
    }
    if json {
        let mut run = run.cloned();
        if let Some(r) = run.as_mut() {
            r.log = None;
        }
        return output::print_json(&json!({
            "schema_version": super::mark::SCHEMA_VERSION,
            "repo": target.slug(),
            "mark": mark,
            "result": result,
            "run": run,
            "recommended_next_commands": [format!(
                "oak mark log {} --repo {} --json",
                output::shell_quote(mark),
                output::shell_quote(&target.slug())
            )],
        }));
    }
    match (result, run) {
        ("timeout", _) => output::warning(&format!("{mark}: gave up waiting (--timeout)")),
        (_, Some(r)) if ok => output::success(&format!("{mark} {result} at {}", short8(&r.commit))),
        (_, Some(r)) => output::warning(&format!("{mark}: {}", r.headline)),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_lines_name_a_step() {
        assert_eq!(step_name("::step nextest"), Some("nextest"));
        assert_eq!(step_name("::step release build\r\n"), Some("release build"));
        assert_eq!(step_name("::step   "), None);
        assert_eq!(step_name("step nextest"), None);
        assert_eq!(step_name(" ::step x"), None);
    }

    #[test]
    fn times_read_roughly_and_exactly() {
        assert_eq!(rough(42), "42s");
        assert_eq!(rough(6 * 60 + 2), "6m");
        assert_eq!(rough(3600 + 5 * 60), "1h 5m");
        assert_eq!(exact(6 * 60 + 2), "6m 2s");
    }

    #[test]
    fn progress_tracks_steps_and_the_tail() {
        let est = RunTimes {
            seconds: 13 * 60,
            steps: vec![StepTime {
                name: "nextest".into(),
                seconds: 420,
            }],
        };
        let mut p = Progress::new("check", Some(est));
        assert!(!p.line("compiling"));
        assert!(p.line("::step nextest"));
        for i in 0..(TAIL_LINES + 10) {
            p.line(&format!("line {i}"));
        }
        let head = p.headline("checking 3f2a8b1c");
        assert!(head.starts_with("checking 3f2a8b1c: nextest, "), "{head}");
        assert!(head.ends_with(" of ~13m"), "{head}");
        let body = p.body("checking 3f2a8b1c");
        let parts: Vec<&str> = body.split("\n\n").collect();
        assert_eq!(parts.len(), 3, "{body}");
        assert!(
            parts[1].starts_with("nextest  0s so far, ~7m 0s"),
            "{}",
            parts[1]
        );
        assert_eq!(parts[2].lines().count(), TAIL_LINES);
        assert!(parts[2].ends_with(&format!("line {}", TAIL_LINES + 9)));
        let wire = p.wire("running");
        assert_eq!(wire["step"], "nextest");
        assert_eq!(wire["steps"][0]["current"], true);
        assert_eq!(wire["estimate_seconds"], 780);
        p.end_step();
        assert_eq!(p.times().steps[0].name, "nextest");
        assert!(p.wire("passed").get("step").is_none());
    }

    #[test]
    fn reports_are_due_on_steps_output_and_time() {
        let mut p = Progress::new("check", None);
        assert!(!p.due(Duration::from_secs(1)));
        p.line("out");
        assert!(
            !p.due(Duration::from_secs(1)),
            "output waits for the interval"
        );
        assert!(p.due(REPORT_EVERY));
        p.line("::step build");
        assert!(p.due(Duration::from_secs(0)), "a step reports at once");
        assert!(p.due(QUIET_REPORT_EVERY), "quiet runs still report");
    }

    #[test]
    fn splitter_holds_partial_lines() {
        let live = Live::new("check", None);
        let mut s = LineSplitter::default();
        s.push(b"::st", &live);
        s.push(b"ep fmt\nhalf", &live);
        live.with(|p| assert_eq!(p.current().map(|c| c.name.as_str()), Some("fmt")));
        s.finish(&live);
        live.with(|p| assert_eq!(p.lines.back().map(String::as_str), Some("half")));
    }

    #[test]
    fn new_lines_finds_the_overlap() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            new_lines(&s(&["a", "b", "c"]), &s(&["b", "c", "d"])),
            &s(&["d"])[..]
        );
        assert_eq!(new_lines(&s(&[]), &s(&["a"])), &s(&["a"])[..]);
        assert_eq!(new_lines(&s(&["a"]), &s(&["a"])), &s(&[])[..]);
        assert_eq!(new_lines(&s(&["x"]), &s(&["y", "z"])), &s(&["y", "z"])[..]);
    }
}
