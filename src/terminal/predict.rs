//! Local echo for another machine's terminal (as in mosh): letters typed on a
//! slow link show at the cursor before that machine echoes them.
//!
//! Nothing is guessed blind. Keys are held as predictions and drawn only once
//! the screen has confirmed one recently: its echo landed in the cell predicted
//! for it and the program's cursor moved on past it. A password prompt or an
//! editor's normal mode, which echo nothing, never confirms, so never shows one.
//! Enter, arrows, control keys, Backspace, a paste, a cursor that isn't where
//! the predictions put it, a wrong guess, or a pause in typing end the run; the
//! next one waits for a confirmation again. Drawn only when echoes take long
//! enough to notice, and only over blank cells.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Echo time at which predictions start to show (below it the real echo wins
/// the race to the screen anyway, and drawing it twice would flicker).
const SHOW_ABOVE: Duration = Duration::from_millis(40);
/// A prediction not confirmed in this long is wrong: (min, max) around 3x the echo time.
const WRONG_AFTER: (Duration, Duration) = (Duration::from_millis(1000), Duration::from_millis(5000));
/// How long a confirmation keeps a run trusted: after a pause, the program may
/// have changed what it does with keys (a prompt opened on its own).
const TRUST_FOR: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq)]
pub enum Key {
    /// A printable character as the program would echo it.
    Char(char),
    /// Anything else: the program may move the cursor, erase, or echo nothing.
    Other,
}

/// What bytes sent to the program mean for prediction.
pub fn key(bytes: &[u8]) -> Key {
    match bytes {
        [b @ 0x20..=0x7e] => Key::Char(*b as char),
        _ => Key::Other,
    }
}

#[derive(Default)]
pub struct Predict {
    /// Keys sent but not yet seen on screen, oldest first.
    pending: VecDeque<(char, Instant)>,
    /// The cell the run of typing started at (the cursor when the first key was
    /// predicted), and how many of its keys the screen has confirmed.
    anchor: Option<(u16, u16)>,
    confirmed: u16,
    /// Until when later keys of the run may show: a while after the last confirmation.
    trusted_until: Option<Instant>,
    /// Smoothed time from a key to its echo.
    echo: Option<Duration>,
}

impl Predict {
    pub fn input(&mut self, key: Key, now: Instant) {
        match key {
            Key::Char(c) => self.pending.push_back((c, now)),
            // Backspace too: echoes of erased keys may still be on their way, so
            // no cell is known for the next key until the screen settles.
            Key::Other => self.reset(),
        }
    }

    /// Ends the run: the screen changed size or was replaced, or keys went that
    /// the program may not echo in place.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.anchor = None;
        self.confirmed = 0;
        self.trusted_until = None;
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// How long an unconfirmed prediction may stay before it counts as wrong.
    pub fn wrong_after(&self) -> Duration {
        self.echo.map_or(WRONG_AFTER.0, |e| e * 3).clamp(WRONG_AFTER.0, WRONG_AFTER.1)
    }

    /// Checks predictions against the screen: `cursor` is the program's cursor cell,
    /// `cell(col, row)` the text there now. Returns what to draw: (col, row, char).
    pub fn reconcile(&mut self, cursor: Option<(u16, u16)>, cols: u16, cell: impl Fn(u16, u16) -> Option<String>, now: Instant) -> Vec<(u16, u16, char)> {
        if self.pending.is_empty() {
            self.anchor = None;
            self.confirmed = 0;
            return Vec::new();
        }
        let Some((ax, ay)) = self.anchor.or(cursor) else {
            self.reset();
            return Vec::new();
        };
        self.anchor = Some((ax, ay));
        let mut took = Vec::new();
        while let Some(&(c, sent)) = self.pending.front() {
            let col = ax.saturating_add(self.confirmed);
            if col >= cols || cell(col, ay).as_deref() != Some(c.encode_utf8(&mut [0; 4])) {
                break;
            }
            self.pending.pop_front();
            self.confirmed += 1;
            took.push(now.saturating_duration_since(sent));
        }
        // The program's cursor follows its echoes: right after the last confirmed
        // key. Anywhere else, it moved for its own reasons (output, a new prompt,
        // a cell that already held the key and wasn't an echo): stop guessing.
        if cursor != Some((ax.saturating_add(self.confirmed), ay)) {
            self.reset();
            return Vec::new();
        }
        if !took.is_empty() {
            self.trusted_until = Some(now + TRUST_FOR);
            for t in took {
                self.echo = Some(self.echo.map_or(t, |e| (e * 7 + t) / 8));
            }
        }
        if self.pending.front().is_some_and(|&(_, sent)| now.saturating_duration_since(sent) > self.wrong_after()) {
            self.reset();
            return Vec::new();
        }
        if self.pending.is_empty() {
            // The next key starts at wherever the cursor is then.
            self.anchor = None;
            self.confirmed = 0;
            return Vec::new();
        }
        if self.trusted_until.is_none_or(|t| now > t) || self.echo.is_none_or(|e| e < SHOW_ABOVE) {
            return Vec::new();
        }
        let drawn: Vec<_> = self
            .pending
            .iter()
            .enumerate()
            .map(|(i, &(c, _))| (ax.saturating_add(self.confirmed).saturating_add(i as u16), ay, c))
            .take_while(|&(col, _, _)| col < cols)
            .collect();
        // Typing into the middle of a line: the program shifts what's right of the
        // cursor, so drawing there would hide it. Show only over blank cells.
        let blank = |col: u16| cell(col, ay).is_none_or(|t| t.trim().is_empty());
        if drawn.iter().all(|&(col, _, _)| blank(col)) { drawn } else { Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-row screen: `text` from column 0, blanks after.
    fn screen(text: &str) -> impl Fn(u16, u16) -> Option<String> + '_ {
        move |col, row| (row == 0).then(|| text.chars().nth(col as usize).map(String::from).unwrap_or_default())
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn keys_read_as_typing() {
        assert_eq!(key(b"a"), Key::Char('a'));
        assert_eq!(key(b" "), Key::Char(' '));
        assert_eq!(key(b"\x7f"), Key::Other, "Backspace");
        assert_eq!(key(b"\r"), Key::Other);
        assert_eq!(key(b"\x1b[A"), Key::Other);
        assert_eq!(key(b"ab"), Key::Other, "a paste or several keys at once ends the run");
        assert_eq!(key("é".as_bytes()), Key::Other);
    }

    #[test]
    fn nothing_shows_until_the_screen_confirms_a_key() {
        let t = Instant::now();
        let mut p = Predict::default();
        p.input(Key::Char('l'), t);
        p.input(Key::Char('s'), t);
        // No echo yet: a password prompt looks exactly like this, so nothing is drawn.
        assert!(p.reconcile(Some((2, 0)), 80, screen("$ "), t + ms(300)).is_empty());
        // 'l' echoes after 300 ms: from now on the rest of the run shows.
        let drawn = p.reconcile(Some((3, 0)), 80, screen("$ l"), t + ms(300));
        assert_eq!(drawn, vec![(3, 0, 's')]);
        p.input(Key::Char(' '), t + ms(350));
        p.input(Key::Char('-'), t + ms(400));
        assert_eq!(p.reconcile(Some((3, 0)), 80, screen("$ l"), t + ms(400)), vec![(3, 0, 's'), (4, 0, ' '), (5, 0, '-')]);
        // Their echoes land: nothing is left to draw.
        assert!(p.reconcile(Some((6, 0)), 80, screen("$ ls -"), t + ms(700)).is_empty());
        assert!(p.is_empty());
    }

    #[test]
    fn a_key_that_never_echoes_is_dropped_and_the_run_ends() {
        let t = Instant::now();
        let mut p = Predict::default();
        p.input(Key::Char('a'), t);
        p.reconcile(Some((0, 0)), 80, screen(""), t);
        p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(200));
        // vim: Escape, then 'j' moves instead of echoing.
        p.input(Key::Other, t + ms(300));
        p.input(Key::Char('j'), t + ms(300));
        assert!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(400)).is_empty(), "a new run is not trusted yet");
        assert!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(1400)).is_empty());
        assert!(p.is_empty(), "past the wrong-after time the guess is gone");
    }

    /// A run confirmed by typing `first` at column 0 of an empty line (echo after 200 ms).
    fn trusted(first: char, t: Instant) -> Predict {
        let mut p = Predict::default();
        p.input(Key::Char(first), t);
        p.reconcile(Some((0, 0)), 80, screen(""), t);
        let line = first.to_string();
        assert!(p.reconcile(Some((1, 0)), 80, screen(&line), t + ms(200)).is_empty());
        assert!(p.trusted_until.is_some());
        p
    }

    #[test]
    fn output_that_moves_the_cursor_ends_the_run_at_once() {
        let t = Instant::now();
        let mut p = trusted('a', t);
        p.input(Key::Char('b'), t + ms(300));
        assert_eq!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(310)), vec![(1, 0, 'b')]);
        // The program printed something else where 'b' was expected and moved on.
        assert!(p.reconcile(Some((2, 0)), 80, screen("aX"), t + ms(500)).is_empty());
        assert!(p.is_empty());
        // Or a line of output arrived and the cursor went to the next row.
        let mut p = trusted('a', t);
        p.input(Key::Char('b'), t + ms(300));
        assert_eq!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(310)), vec![(1, 0, 'b')]);
        assert!(p.reconcile(Some((0, 1)), 80, screen("a"), t + ms(400)).is_empty());
        assert!(p.is_empty());
    }

    #[test]
    fn a_key_already_under_the_cursor_is_not_a_confirmation() {
        let t = Instant::now();
        let mut p = Predict::default();
        // A form field padded with spaces, and a prompt that echoes nothing: space matches
        // the cell under the cursor, but the cursor doesn't move, so it isn't an echo.
        p.input(Key::Char(' '), t);
        p.input(Key::Char('s'), t);
        assert!(p.reconcile(Some((0, 0)), 80, screen("    "), t + ms(200)).is_empty());
        assert!(p.is_empty(), "the run ended untrusted");
        assert!(p.trusted_until.is_none());
    }

    #[test]
    fn backspace_ends_the_run() {
        let t = Instant::now();
        let mut p = trusted('a', t);
        p.input(Key::Char('x'), t + ms(250));
        assert_eq!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(260)), vec![(1, 0, 'x')]);
        p.input(key(b"\x7f"), t + ms(270));
        assert!(p.is_empty(), "the erased key is no longer drawn");
        // 'x' and its erase are still on their way: 'c' is not placed until one echoes.
        p.input(Key::Char('c'), t + ms(280));
        assert!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(290)).is_empty());
        assert!(p.reconcile(Some((2, 0)), 80, screen("ax"), t + ms(500)).is_empty(), "the late echo of 'x' ends it");
        assert!(p.is_empty());
    }

    #[test]
    fn a_pause_in_typing_ends_the_trust() {
        let t = Instant::now();
        let mut p = trusted('a', t);
        // Seconds later a prompt may have opened on its own: wait for an echo again.
        p.input(Key::Char('s'), t + ms(4000));
        assert!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(4010)).is_empty());
        p.input(Key::Char('e'), t + ms(4020));
        assert_eq!(p.reconcile(Some((2, 0)), 80, screen("as"), t + ms(4200)), vec![(2, 0, 'e')]);
    }

    #[test]
    fn nothing_is_drawn_over_text_right_of_the_cursor() {
        let t = Instant::now();
        let mut p = trusted('a', t);
        p.input(Key::Char('b'), t + ms(300));
        assert_eq!(p.reconcile(Some((1, 0)), 80, screen("a end"), t + ms(310)), vec![(1, 0, 'b')], "a blank cell under it is fine");
        assert!(p.reconcile(Some((1, 0)), 80, screen("aend"), t + ms(320)).is_empty(), "it would hide 'e'");
        assert!(!p.is_empty(), "still tracked, just not drawn");
    }

    #[test]
    fn a_fast_link_draws_nothing() {
        let t = Instant::now();
        let mut p = Predict::default();
        p.input(Key::Char('a'), t);
        p.input(Key::Char('b'), t);
        p.reconcile(Some((0, 0)), 80, screen(""), t);
        assert!(p.reconcile(Some((1, 0)), 80, screen("a"), t + ms(5)).is_empty(), "echoes in 5 ms beat any drawing");
    }

    #[test]
    fn predictions_stop_at_the_right_edge() {
        let t = Instant::now();
        let mut p = Predict::default();
        for c in "abcd".chars() {
            p.input(Key::Char(c), t);
        }
        p.reconcile(Some((0, 0)), 3, screen(""), t);
        assert_eq!(p.reconcile(Some((1, 0)), 3, screen("a"), t + ms(200)), vec![(1, 0, 'b'), (2, 0, 'c')]);
    }

    fn on_screen(p: &mut Predict, vt: &mut crate::vt::Vt, now: Instant) -> Vec<(u16, u16, char)> {
        let f = vt.frame();
        p.reconcile(f.cursor_cell, vt.cols, |c, r| f.rows.get(r as usize)?.get(c as usize).map(|x| x.text.clone()), now)
    }

    /// Claude Code's prompt: each key is echoed inside a synchronized update that
    /// hides the cursor, redraws the box's lower lines, and puts the cursor back
    /// on the input line after the new letter.
    #[test]
    fn an_agent_prompt_confirms_through_a_real_screen() {
        let t = Instant::now();
        let mut vt = crate::vt::Vt::new(40, 8);
        vt.write(b"\x1b[?2026h\x1b[?25l\r\n\x1b[38;2;99;99;99m\xe2\x94\x80\xe2\x94\x80\x1b[39m\r\n> \r\n\r\n  ? for shortcuts\x1b[2A\r\x1b[2C\x1b[?25h\x1b[?2026l");
        let echo = |c: char, col: usize| format!("\x1b[?2026h\x1b[?25l\x1b[{col}D\x1b[2B\r\x1b[{col}C\x1b[2A{c}\r\n\r\n\r\n\x1b[{}C\x1b[3A\x1b[?25h\x1b[?2026l", col + 1);
        let mut p = Predict::default();
        p.input(Key::Char('h'), t);
        p.input(Key::Char('i'), t + ms(20));
        assert!(on_screen(&mut p, &mut vt, t + ms(30)).is_empty(), "the run isn't confirmed yet");
        vt.write(echo('h', 2).as_bytes());
        assert_eq!(on_screen(&mut p, &mut vt, t + ms(250)), vec![(3, 2, 'i')], "'h' echoed where predicted; 'i' shows ahead of its echo");
        p.input(Key::Char('!'), t + ms(260));
        assert_eq!(on_screen(&mut p, &mut vt, t + ms(270)), vec![(3, 2, 'i'), (4, 2, '!')]);
        vt.write(echo('i', 3).as_bytes());
        vt.write(echo('!', 4).as_bytes());
        assert!(on_screen(&mut p, &mut vt, t + ms(520)).is_empty());
        assert!(p.is_empty(), "every prediction confirmed");
    }

    #[test]
    fn the_wrong_after_time_follows_the_echo_time() {
        let mut p = Predict::default();
        assert_eq!(p.wrong_after(), ms(1000));
        p.echo = Some(ms(800));
        assert_eq!(p.wrong_after(), ms(2400));
        p.echo = Some(ms(4000));
        assert_eq!(p.wrong_after(), ms(5000));
    }
}
