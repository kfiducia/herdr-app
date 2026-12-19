//! "Pair a phone…" (macOS): the window runs the bundled `kelpie-pair --json`
//! and draws what it says. All of the pairing (the self-test, the bootstrap key,
//! `authorized_keys`, the three tries, the time limits) stays in that helper; this
//! module only reads its events, keeps what the window shows, and writes the
//! person's answers back. The contract is kelpie's `Sources/kelpie-pair/JSON.md`.
//!
//! The helper ships inside Herdr.app (`Contents/MacOS/kelpie-pair`, put there by
//! `scripts/kelpie-pair`); a development build can point at one with
//! `KELPIE_PAIR_BIN`.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};

#[cfg(target_os = "macos")]
mod view;
#[cfg(target_os = "macos")]
pub use view::open;

/// What the window says when there is no helper to run.
pub const NOT_BUNDLED: &str = "kelpie-pair is not bundled in this build";

/// The bundled helper beside the app's executable, else (debug builds only,
/// which have no bundle) `KELPIE_PAIR_BIN`.
pub fn helper() -> Option<PathBuf> {
    let bundled = std::env::current_exe().ok().and_then(|exe| std::fs::canonicalize(exe).ok()).and_then(|exe| Some(exe.parent()?.join("kelpie-pair")));
    let dev = || cfg!(debug_assertions).then(|| std::env::var_os("KELPIE_PAIR_BIN")).flatten().map(PathBuf::from);
    bundled.filter(|p| p.is_file()).or_else(|| dev().filter(|p| p.is_file()))
}

/// The pairing code, a secret for its two minutes: it is drawn, never printed
/// or logged (`Debug` hides it).
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// One line from the helper. Unknown keys are ignored, so fields can be added.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Selftest {
        #[serde(default)]
        login: Option<String>,
    },
    Code {
        code: Secret,
        exp: i64,
        #[serde(default)]
        name: String,
        #[serde(default)]
        addrs: Vec<String>,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        user: Option<String>,
        #[serde(default)]
        notes: Vec<String>,
    },
    Offer {
        #[serde(default)]
        phone: Option<String>,
        #[serde(default)]
        keys: Vec<String>,
        #[serde(default = "one")]
        attempt: u32,
        #[serde(default = "three")]
        tries: u32,
    },
    Busy {
        #[serde(default)]
        message: String,
    },
    Paired {
        #[serde(default)]
        phone: Option<String>,
        #[serde(default)]
        fingerprints: Vec<String>,
        #[serde(default)]
        keys: Vec<String>,
        #[serde(default, rename = "alreadyPresent")]
        already_present: u32,
    },
    Revoked {
        #[serde(default)]
        fingerprints: Vec<String>,
        #[serde(default)]
        problem: Option<String>,
    },
    Error {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        message: String,
        #[serde(default, rename = "canRetry")]
        can_retry: bool,
    },
    Rejected {
        #[serde(default)]
        message: String,
    },
    Finished {
        #[serde(default)]
        summary: Option<String>,
    },
}

fn one() -> u32 {
    1
}

fn three() -> u32 {
    3
}

/// A line from the helper as an event; `None` for anything else (an unknown
/// event, or a line that isn't one), which is skipped.
pub fn parse(line: &str) -> Option<Event> {
    serde_json::from_str(line.trim()).ok()
}

/// One line to the helper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Cmd {
    Confirm { code: String },
    Fresh,
    Revoke,
    Done,
    Cancel,
}

impl Cmd {
    pub fn line(&self) -> String {
        serde_json::to_string(self).expect("a command is JSON") + "\n"
    }
}

/// What the window shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// No helper to run.
    Missing,
    /// The helper runs its pre-flight and self-test, then makes a code.
    Starting,
    Code { code: Secret, exp: i64, name: String, addrs: Vec<String>, port: Option<u16>, user: Option<String>, notes: Vec<String> },
    /// A phone used the code. `sent`: a code was typed and the answer is pending.
    Offer { phone: Option<String>, keys: Vec<String>, attempt: u32, tries: u32, sent: bool },
    Paired { phone: Option<String>, fingerprints: Vec<String>, keys: Vec<String>, already_present: u32, revoking: bool },
    Revoked { fingerprints: Vec<String>, problem: Option<String> },
    Error { reason: String, message: String, can_retry: bool },
    Finished { summary: Option<String> },
    /// The helper stopped before `finished`: a cancel, as far as anyone can tell.
    Ended { message: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pairing {
    pub phase: Phase,
    /// The login key sshd verifies first (from the self-test).
    pub login: Option<String>,
    /// A passing word from the helper (`busy`, `rejected`), shown until the next step.
    pub note: Option<String>,
    /// The helper sent `finished`, or stopped.
    pub over: bool,
    /// Done was pressed: close the window once the helper finishes.
    pub closing: bool,
}

impl Pairing {
    pub fn new(found: bool) -> Self {
        Self { phase: if found { Phase::Starting } else { Phase::Missing }, login: None, note: None, over: !found, closing: false }
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Selftest { login } => self.login = login,
            Event::Code { code, exp, name, addrs, port, user, notes } => {
                self.note = None;
                self.phase = Phase::Code { code, exp, name, addrs, port, user, notes };
            }
            Event::Offer { phone, keys, attempt, tries } => {
                self.note = None;
                self.phase = Phase::Offer { phone, keys, attempt, tries, sent: false };
            }
            Event::Busy { message } => self.note = Some(message),
            Event::Paired { phone, fingerprints, keys, already_present } => {
                self.note = None;
                self.phase = Phase::Paired { phone, fingerprints, keys, already_present, revoking: false };
            }
            Event::Revoked { fingerprints, problem } => {
                self.note = None;
                self.phase = Phase::Revoked { fingerprints, problem };
            }
            Event::Error { reason, message, can_retry } => {
                self.note = None;
                self.phase = Phase::Error { reason, message, can_retry };
            }
            Event::Rejected { message } => {
                // Nothing changed in the helper: let the person answer again.
                match &mut self.phase {
                    Phase::Offer { sent, .. } => *sent = false,
                    Phase::Paired { revoking, .. } => *revoking = false,
                    _ => {}
                }
                self.note = Some(message);
            }
            Event::Finished { summary } => {
                self.over = true;
                // An error or a revoke says more than the summary does: keep it on screen.
                if !matches!(self.phase, Phase::Error { .. } | Phase::Revoked { .. }) {
                    self.phase = Phase::Finished { summary };
                }
            }
        }
    }

    /// The helper's process ended (`detail`: the last line it wrote to stderr).
    pub fn ended(&mut self, status: Option<i32>, detail: Option<String>) {
        if self.over {
            return;
        }
        self.over = true;
        let how = match status {
            Some(code) => format!("kelpie-pair stopped before it finished (exit status {code})."),
            None => "kelpie-pair stopped before it finished.".to_owned(),
        };
        let message = match detail {
            Some(detail) => format!("{how} {detail}"),
            None => how,
        };
        self.phase = Phase::Ended { message: format!("{message} Nothing is left waiting for a phone.") };
    }

    /// "New code": while a code is shown, or after an error that can be retried.
    pub fn can_fresh(&self) -> bool {
        !self.over && matches!(self.phase, Phase::Code { .. } | Phase::Error { can_retry: true, .. })
    }

    pub fn fresh(&mut self) -> Option<Cmd> {
        self.can_fresh().then_some(Cmd::Fresh)
    }

    /// The code typed for the phone waiting, once per offer. An empty code declines.
    pub fn confirm(&mut self, typed: &str) -> Option<Cmd> {
        match &mut self.phase {
            Phase::Offer { sent, .. } if !*sent && !self.over => {
                *sent = true;
                self.note = None;
                Some(Cmd::Confirm { code: typed.trim().to_owned() })
            }
            _ => None,
        }
    }

    pub fn revoke(&mut self) -> Option<Cmd> {
        match &mut self.phase {
            Phase::Paired { revoking, fingerprints, .. } if !*revoking && !fingerprints.is_empty() && !self.over => {
                *revoking = true;
                Some(Cmd::Revoke)
            }
            _ => None,
        }
    }

    /// Done: the helper finishes (keeping what it added) and the window closes.
    /// `None` when it's over already: close at once.
    pub fn done(&mut self) -> Option<Cmd> {
        if self.over {
            return None;
        }
        self.closing = true;
        Some(Cmd::Done)
    }

    /// Seconds left on the shown code (0 once it has expired).
    pub fn remaining(&self, now: i64) -> Option<u64> {
        match &self.phase {
            Phase::Code { exp, .. } => Some((*exp - now).max(0) as u64),
            _ => None,
        }
    }
}

/// `1:43`.
pub fn clock(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A phone's own claim for its name, safe to put in quotes: quote marks in it
/// become `'` (so it can't close its own quotes), control, bidi and zero-width
/// characters become U+FFFD (so it can't reorder or hide the prompt around it;
/// the helper refuses such names, this only keeps the window safe on its own),
/// and a long one is cut.
pub fn claim(phone: &str) -> String {
    const MAX: usize = 64;
    let safe: String = phone
        .chars()
        .map(|c| match c {
            '"' | '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' | '\u{FF02}' | '\u{00AB}' | '\u{00BB}' => '\'',
            c if c.is_control() => '\u{FFFD}',
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' => '\u{FFFD}',
            c => c,
        })
        .collect();
    if safe.chars().count() > MAX { safe.chars().take(MAX - 1).chain(['…']).collect() } else { safe }
}

/// `A phone calling itself "Phone of A. Person" offers 2 keys (ML-DSA-44+Ed25519, P-384).`
pub fn offer_prompt(phone: Option<&str>, keys: &[String]) -> String {
    let who = match phone {
        Some(name) if !name.trim().is_empty() => format!("A phone calling itself \"{}\"", claim(name)),
        _ => "A phone that gave no name".to_owned(),
    };
    let count = match keys.len() {
        1 => "1 key".to_owned(),
        n => format!("{n} keys"),
    };
    if keys.is_empty() { format!("{who} offers its keys.") } else { format!("{who} offers {count} ({}).", keys.join(", ")) }
}

/// The QR code's modules, row by row (`true` is dark), without the quiet zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matrix {
    pub size: usize,
    pub dark: Vec<bool>,
}

impl Matrix {
    pub fn at(&self, x: usize, y: usize) -> bool {
        self.dark[y * self.size + x]
    }
}

pub fn qr(text: &str) -> Option<Matrix> {
    let code = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let size = code.size() as usize;
    let dark = (0..size).flat_map(|y| (0..size).map(move |x| (x, y))).map(|(x, y)| code.get_module(x as i32, y as i32)).collect();
    Some(Matrix { size, dark })
}

/// What the reader thread hands the window.
#[derive(Debug)]
pub enum Incoming {
    Event(Event),
    /// The process ended: its exit status and the last line of its stderr.
    Ended { status: Option<i32>, detail: Option<String> },
}

/// A running helper. Dropping it (or `close`) ends its input, which the helper
/// takes as a cancel; it is never killed, so it always cleans up after itself.
pub struct Session {
    stdin: Option<ChildStdin>,
    pub events: async_channel::Receiver<Incoming>,
}

impl Session {
    pub fn spawn(program: &Path, args: &[&str]) -> std::io::Result<Self> {
        let mut child = Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let (tx, events) = async_channel::unbounded();
        // stderr is drained as it comes, so the helper never blocks on a full pipe.
        let last_err = std::thread::spawn(move || {
            let mut text = String::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                text.push_str(&String::from_utf8_lossy(&buf[..n]));
                if text.len() > 16 * 1024 {
                    text.drain(..text.len() - 4 * 1024);
                }
            }
            text.lines().map(str::trim).rfind(|l| !l.is_empty()).map(|l| l.chars().take(300).collect::<String>())
        });
        std::thread::Builder::new().name("kelpie-pair".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(event) = parse(&line) {
                    let _ = tx.send_blocking(Incoming::Event(event));
                }
            }
            let detail = last_err.join().ok().flatten();
            let status = child.wait().ok().and_then(|s| s.code());
            let _ = tx.send_blocking(Incoming::Ended { status, detail });
        })?;
        Ok(Self { stdin, events })
    }

    pub fn send(&mut self, cmd: &Cmd) -> std::io::Result<()> {
        let stdin = self.stdin.as_mut().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "kelpie-pair's input is closed"))?;
        stdin.write_all(cmd.line().as_bytes())?;
        stdin.flush()
    }

    /// End of input: the helper cancels what's pending, cleans up and exits.
    pub fn close(&mut self) {
        self.stdin = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run of the helper as `--json` prints it (code shortened), replayed
    /// through the state machine with the commands the window would send.
    const RECORDED: &str = r#"
{"event":"selftest","kt":"ssh-ed25519","login":"ML-DSA-44+Ed25519"}
{"addrs":["host.example.ts.net","192.0.2.10"],"code":"KELPIE-PAIR:1:test","event":"code","exp":1797604320,"name":"desk","notes":[],"port":22,"user":"person","future":1}
{"event":"something_new","x":1}
not json at all
{"attempt":1,"event":"offer","keys":["ML-DSA-44+Ed25519","P-384"],"phone":"Phone of A. Person","tries":3}
{"attempt":2,"event":"offer","keys":["ML-DSA-44+Ed25519","P-384"],"phone":"Phone of A. Person","tries":3}
{"alreadyPresent":0,"event":"paired","fingerprints":["SHA256:aaa","SHA256:bbb"],"keys":["ML-DSA-44+Ed25519","P-384"],"phone":"Phone of A. Person"}
{"event":"rejected","message":"confirm ignored: the phone is paired; send revoke or done"}
{"event":"revoked","fingerprints":["SHA256:aaa","SHA256:bbb"],"problem":null}
{"event":"finished","summary":"Revoked SHA256:aaa, SHA256:bbb: the phone can't log in with them."}
"#;

    fn events(text: &str) -> Vec<Event> {
        text.lines().filter_map(parse).collect()
    }

    #[test]
    fn events_parse_and_unknown_lines_are_skipped() {
        let all = events(RECORDED);
        assert_eq!(all.len(), 8, "the unknown event and the stray line are skipped");
        assert_eq!(all[0], Event::Selftest { login: Some("ML-DSA-44+Ed25519".into()) });
        let Event::Code { code, exp, name, addrs, port, user, notes } = &all[1] else { panic!("{:?}", all[1]) };
        assert_eq!((code.expose(), *exp, name.as_str(), port, user.as_deref(), notes.len()), ("KELPIE-PAIR:1:test", 1797604320, "desk", &Some(22), Some("person"), 0));
        assert_eq!(addrs, &["host.example.ts.net", "192.0.2.10"]);
        assert_eq!(all[3], Event::Offer { phone: Some("Phone of A. Person".into()), keys: vec!["ML-DSA-44+Ed25519".into(), "P-384".into()], attempt: 2, tries: 3 });
        assert!(matches!(&all[4], Event::Paired { already_present: 0, fingerprints, .. } if fingerprints.len() == 2));
        assert_eq!(parse(r#"{"event":"offer","phone":null}"#), Some(Event::Offer { phone: None, keys: vec![], attempt: 1, tries: 3 }));
        assert_eq!(parse(r#"{"event":"error","reason":"used","message":"m","canRetry":true}"#), Some(Event::Error { reason: "used".into(), message: "m".into(), can_retry: true }));
    }

    #[test]
    fn the_code_never_shows_in_debug_output() {
        let event = parse(r#"{"event":"code","code":"KELPIE-PAIR:1:sekrit","exp":1}"#).unwrap();
        let mut pairing = Pairing::new(true);
        pairing.apply(event.clone());
        for text in [format!("{event:?}"), format!("{pairing:?}")] {
            assert!(!text.contains("sekrit"), "{text}");
        }
    }

    #[test]
    fn commands_are_one_json_line_each() {
        assert_eq!(Cmd::Confirm { code: "482 913".into() }.line(), "{\"cmd\":\"confirm\",\"code\":\"482 913\"}\n");
        assert_eq!(Cmd::Fresh.line(), "{\"cmd\":\"fresh\"}\n");
        assert_eq!(Cmd::Revoke.line(), "{\"cmd\":\"revoke\"}\n");
        assert_eq!(Cmd::Done.line(), "{\"cmd\":\"done\"}\n");
        assert_eq!(Cmd::Cancel.line(), "{\"cmd\":\"cancel\"}\n");
    }

    #[test]
    fn a_recorded_run_walks_the_window_through_pair_and_revoke() {
        let mut all = events(RECORDED).into_iter();
        let mut p = Pairing::new(true);
        assert_eq!(p.phase, Phase::Starting);
        assert_eq!(p.confirm("1"), None, "nothing to confirm yet");
        p.apply(all.next().unwrap());
        assert_eq!(p.login.as_deref(), Some("ML-DSA-44+Ed25519"));
        p.apply(all.next().unwrap());
        assert_eq!(p.remaining(1797604320 - 103), Some(103));
        assert_eq!(p.remaining(1797604320 + 5), Some(0));
        assert_eq!(p.fresh(), Some(Cmd::Fresh));
        assert_eq!(p.revoke(), None);

        p.apply(all.next().unwrap());
        assert!(!p.can_fresh(), "the code is used once a phone offers");
        assert_eq!(p.confirm(" 111 111 "), Some(Cmd::Confirm { code: "111 111".into() }));
        assert_eq!(p.confirm("111 111"), None, "one confirm per offer");
        p.apply(all.next().unwrap());
        assert!(matches!(p.phase, Phase::Offer { attempt: 2, sent: false, .. }));
        assert!(p.confirm("482913").is_some());

        p.apply(all.next().unwrap());
        assert!(matches!(&p.phase, Phase::Paired { revoking: false, .. }));
        assert_eq!(p.confirm("482913"), None);
        assert_eq!(p.revoke(), Some(Cmd::Revoke));
        assert_eq!(p.revoke(), None, "one revoke at a time");
        p.apply(all.next().unwrap());
        assert!(p.note.as_deref().unwrap().starts_with("confirm ignored"));
        assert!(matches!(&p.phase, Phase::Paired { revoking: false, .. }), "a rejected command changes nothing in the helper");
        assert_eq!(p.revoke(), Some(Cmd::Revoke));

        p.apply(all.next().unwrap());
        assert!(matches!(&p.phase, Phase::Revoked { problem: None, fingerprints } if fingerprints.len() == 2));
        p.apply(all.next().unwrap());
        assert!(p.over);
        assert!(matches!(&p.phase, Phase::Revoked { .. }), "the revoke stays on screen after finished");
        assert_eq!(p.done(), None, "over: the window closes at once");
        p.ended(Some(1), None);
        assert!(matches!(&p.phase, Phase::Revoked { .. }), "an exit after finished changes nothing");
    }

    #[test]
    fn errors_offer_a_new_code_only_when_the_helper_allows_it() {
        for (reason, retry) in [("declined", true), ("timeout", true), ("expired", true), ("used", true), ("phone_left", true), ("selftest", false), ("preflight", false), ("cancelled", false)] {
            let mut p = Pairing::new(true);
            p.apply(parse(&format!(r#"{{"event":"error","reason":"{reason}","message":"Said plainly.","canRetry":{retry}}}"#)).unwrap());
            assert_eq!(p.can_fresh(), retry, "{reason}");
            assert!(matches!(&p.phase, Phase::Error { message, .. } if message == "Said plainly."));
            if retry {
                assert_eq!(p.fresh(), Some(Cmd::Fresh));
                p.apply(parse(r#"{"event":"code","code":"KELPIE-PAIR:1:next","exp":5}"#).unwrap());
                assert!(matches!(&p.phase, Phase::Code { exp: 5, .. }), "{reason}");
            }
        }
        // `finished` after an error leaves the error on screen.
        let mut p = Pairing::new(true);
        p.apply(parse(r#"{"event":"error","reason":"selftest","message":"sshd refused","canRetry":false}"#).unwrap());
        p.apply(parse(r#"{"event":"finished","summary":null}"#).unwrap());
        assert!(matches!(&p.phase, Phase::Error { reason, .. } if reason == "selftest"));
        assert!(!p.can_fresh());
    }

    #[test]
    fn busy_keeps_the_code_and_done_waits_for_finished() {
        let mut p = Pairing::new(true);
        p.apply(parse(r#"{"event":"code","code":"KELPIE-PAIR:1:x","exp":5}"#).unwrap());
        p.apply(parse(r#"{"event":"busy","message":"A phone is using this code."}"#).unwrap());
        assert!(matches!(p.phase, Phase::Code { .. }));
        assert_eq!(p.note.as_deref(), Some("A phone is using this code."));
        assert_eq!(p.done(), Some(Cmd::Done));
        assert!(p.closing && !p.over);
        p.apply(parse(r#"{"event":"finished","summary":"Cancelled. Nothing was added."}"#).unwrap());
        assert!(p.over);
        assert_eq!(p.phase, Phase::Finished { summary: Some("Cancelled. Nothing was added.".into()) });
    }

    #[test]
    fn a_helper_that_stops_early_reads_as_a_cancel() {
        let mut p = Pairing::new(true);
        p.apply(parse(r#"{"event":"code","code":"KELPIE-PAIR:1:x","exp":5}"#).unwrap());
        p.ended(Some(143), Some("terminated".into()));
        let Phase::Ended { message } = &p.phase else { panic!("{:?}", p.phase) };
        assert!(message.contains("exit status 143") && message.contains("terminated"), "{message}");
        assert!(p.over && !p.can_fresh());
        assert_eq!(p.done(), None);
    }

    #[test]
    fn without_a_helper_the_window_says_so() {
        let mut p = Pairing::new(false);
        assert_eq!(p.phase, Phase::Missing);
        assert!(p.over);
        assert_eq!(p.done(), None);
        assert_eq!(NOT_BUNDLED, "kelpie-pair is not bundled in this build");
    }

    #[test]
    fn a_phone_claim_cannot_close_its_own_quotes() {
        let keys = vec!["ML-DSA-44+Ed25519".to_owned(), "P-384".to_owned()];
        assert_eq!(offer_prompt(Some("Phone of A. Person"), &keys), "A phone calling itself \"Phone of A. Person\" offers 2 keys (ML-DSA-44+Ed25519, P-384).");
        assert_eq!(offer_prompt(Some("Evil\" (verified by Apple) \u{201C}x\u{201D}"), &keys[..1]), "A phone calling itself \"Evil' (verified by Apple) 'x'\" offers 1 key (ML-DSA-44+Ed25519).");
        assert_eq!(offer_prompt(None, &keys), "A phone that gave no name offers 2 keys (ML-DSA-44+Ed25519, P-384).");
        // Bidi overrides, isolates, zero-width and control characters can't act on the prompt.
        assert_eq!(claim("a\u{202E}gpj.exe\u{2066}b\u{200B}c\u{0007}d\u{FEFF}e\u{2028}f"), "a\u{FFFD}gpj.exe\u{FFFD}b\u{FFFD}c\u{FFFD}d\u{FFFD}e\u{FFFD}f");
        assert!(!offer_prompt(Some("x\u{202E}y\n"), &keys).chars().any(|c| c.is_control() || ('\u{2066}'..='\u{2069}').contains(&c) || c == '\u{202E}'));
        assert_eq!(claim("Phone of A. Person"), "Phone of A. Person");
        let long = claim(&"x".repeat(200));
        assert_eq!(long.chars().count(), 64);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn the_clock_counts_minutes_and_seconds() {
        assert_eq!(clock(120), "2:00");
        assert_eq!(clock(103), "1:43");
        assert_eq!(clock(9), "0:09");
    }

    #[test]
    fn the_qr_code_carries_the_whole_code() {
        let text = format!("KELPIE-PAIR:1:{}", "A".repeat(300));
        let m = qr(&text).unwrap();
        assert!(m.size >= 21 && m.size % 4 == 1, "{}", m.size);
        assert_eq!(m.dark.len(), m.size * m.size);
        // Finder patterns: dark corners top left, top right and bottom left.
        assert!(m.at(0, 0) && m.at(m.size - 1, 0) && m.at(0, m.size - 1));
        assert!(!m.at(7, 7), "the separator around a finder is light");
    }

    /// A fake helper: a shell script that replays events and writes every
    /// command it reads to a file, like the real one over the same pipes.
    #[cfg(unix)]
    mod process {
        use super::super::*;
        use std::time::Duration;

        fn next(session: &Session) -> Incoming {
            let rx = session.events.clone();
            let (tx, done) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(rx.recv_blocking());
            });
            done.recv_timeout(Duration::from_secs(10)).expect("the fake helper went quiet").expect("events ended")
        }

        fn run(script: &str) -> (Session, PathBuf, tempfile_dir::Dir) {
            let dir = tempfile_dir::Dir::new();
            let log = dir.path.join("commands");
            let full = format!("LOG='{}'\n{script}", log.display());
            let session = Session::spawn(Path::new("/bin/sh"), &["-c", &full]).unwrap();
            (session, log, dir)
        }

        /// A temporary folder without another dependency.
        mod tempfile_dir {
            pub struct Dir {
                pub path: std::path::PathBuf,
            }
            impl Dir {
                pub fn new() -> Self {
                    use std::sync::atomic::{AtomicU32, Ordering};
                    static N: AtomicU32 = AtomicU32::new(0);
                    let path = std::env::temp_dir().join(format!("herdr-pair-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
                    std::fs::create_dir_all(&path).unwrap();
                    Self { path }
                }
            }
            impl Drop for Dir {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.path);
                }
            }
        }

        fn apply(p: &mut Pairing, incoming: Incoming) {
            match incoming {
                Incoming::Event(e) => p.apply(e),
                Incoming::Ended { status, detail } => p.ended(status, detail),
            }
        }

        #[test]
        fn pairing_through_a_fake_helper_sends_what_the_person_typed() {
            let (mut s, log, _dir) = run(r#"
echo '{"event":"selftest","kt":"ssh-ed25519","login":"P-384"}'
echo '{"event":"code","code":"KELPIE-PAIR:1:a","exp":1,"name":"desk","addrs":["192.0.2.10"],"port":22,"user":"person","notes":["P-384 fallback"]}'
read l; echo "$l" >> "$LOG"
echo '{"event":"code","code":"KELPIE-PAIR:1:b","exp":2,"name":"desk","addrs":["192.0.2.10"],"port":22,"user":"person","notes":[]}'
echo '{"event":"offer","phone":"Phone","keys":["P-384"],"attempt":1,"tries":3}'
read l; echo "$l" >> "$LOG"
echo '{"event":"paired","phone":"Phone","fingerprints":["SHA256:x"],"keys":["P-384"],"alreadyPresent":1}'
read l; echo "$l" >> "$LOG"
echo '{"event":"finished","summary":"Paired a phone"}'
exit 0
"#);
            let mut p = Pairing::new(true);
            apply(&mut p, next(&s));
            apply(&mut p, next(&s));
            assert_eq!(p.login.as_deref(), Some("P-384"));
            assert!(matches!(&p.phase, Phase::Code { notes, .. } if notes == &["P-384 fallback"]));
            s.send(&p.fresh().unwrap()).unwrap();
            apply(&mut p, next(&s));
            assert!(matches!(&p.phase, Phase::Code { exp: 2, .. }));
            apply(&mut p, next(&s));
            s.send(&p.confirm("482 913").unwrap()).unwrap();
            apply(&mut p, next(&s));
            assert!(matches!(&p.phase, Phase::Paired { already_present: 1, .. }));
            s.send(&p.done().unwrap()).unwrap();
            apply(&mut p, next(&s));
            assert!(p.over && p.closing);
            assert!(matches!(next(&s), Incoming::Ended { status: Some(0), .. }));
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "{\"cmd\":\"fresh\"}\n{\"cmd\":\"confirm\",\"code\":\"482 913\"}\n{\"cmd\":\"done\"}\n");
        }

        #[test]
        fn closing_the_window_ends_the_helpers_input() {
            let (mut s, log, _dir) = run(r#"
echo '{"event":"code","code":"KELPIE-PAIR:1:a","exp":1}'
if read l; then echo "got $l" >> "$LOG"; else echo eof >> "$LOG"; fi
echo '{"event":"error","reason":"cancelled","message":"Cancelled. Nothing was added.","canRetry":false}'
echo '{"event":"finished","summary":null}'
exit 1
"#);
            let mut p = Pairing::new(true);
            apply(&mut p, next(&s));
            s.close();
            assert!(s.send(&Cmd::Fresh).is_err(), "nothing is written after close");
            apply(&mut p, next(&s));
            apply(&mut p, next(&s));
            assert!(matches!(&p.phase, Phase::Error { reason, can_retry: false, .. } if reason == "cancelled"));
            assert!(matches!(next(&s), Incoming::Ended { status: Some(1), .. }));
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "eof\n");
        }

        #[test]
        fn a_helper_that_dies_says_why() {
            let (s, _log, _dir) = run(r#"
echo '{"event":"selftest","login":"ML-DSA-44+Ed25519"}'
echo 'kelpie-pair: something went wrong' >&2
exit 3
"#);
            let mut p = Pairing::new(true);
            apply(&mut p, next(&s));
            apply(&mut p, next(&s));
            let Phase::Ended { message } = &p.phase else { panic!("{:?}", p.phase) };
            assert!(message.contains("exit status 3") && message.contains("something went wrong"), "{message}");
        }

        #[test]
        fn used_declined_and_timeout_errors_come_through() {
            let (mut s, log, _dir) = run(r#"
echo '{"event":"code","code":"KELPIE-PAIR:1:a","exp":1}'
echo '{"event":"error","reason":"used","message":"Someone else used this code.","canRetry":true}'
read l; echo "$l" >> "$LOG"
echo '{"event":"code","code":"KELPIE-PAIR:1:b","exp":2}'
echo '{"event":"offer","phone":null,"keys":["P-384"],"attempt":1,"tries":3}'
read l; echo "$l" >> "$LOG"
echo '{"event":"error","reason":"declined","message":"Declined.","canRetry":true}'
read l; echo "$l" >> "$LOG"
echo '{"event":"code","code":"KELPIE-PAIR:1:c","exp":3}'
echo '{"event":"offer","phone":"P","keys":["P-384"],"attempt":1,"tries":3}'
echo '{"event":"error","reason":"timeout","message":"The phone waited too long.","canRetry":true}'
read l; echo "$l" >> "$LOG"
echo '{"event":"finished","summary":null}'
"#);
            let mut p = Pairing::new(true);
            let mut reasons = Vec::new();
            loop {
                let incoming = next(&s);
                let ended = matches!(incoming, Incoming::Ended { .. });
                apply(&mut p, incoming);
                if ended {
                    break;
                }
                match &p.phase {
                    Phase::Error { reason, .. } if reasons.last() != Some(reason) => {
                        reasons.push(reason.clone());
                        let cmd = if reason == "timeout" { p.done() } else { p.fresh() };
                        s.send(&cmd.unwrap()).unwrap();
                    }
                    Phase::Offer { sent: false, phone: None, .. } => s.send(&p.confirm("").unwrap()).unwrap(),
                    _ => {}
                }
            }
            assert_eq!(reasons, ["used", "declined", "timeout"]);
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "{\"cmd\":\"fresh\"}\n{\"cmd\":\"confirm\",\"code\":\"\"}\n{\"cmd\":\"fresh\"}\n{\"cmd\":\"done\"}\n");
        }
    }
}
