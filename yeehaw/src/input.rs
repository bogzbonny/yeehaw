//! Byte-level terminal input decoder.
//!
//! crossterm 0.28 (the version yeehaw uses) does not decode xterm
//! `modifyOtherKeys` sequences (`CSI 27 ; modifiers ; codepoint ~`), so a
//! terminal that reports Ctrl+I as `CSI 27;5;105~` would lose the key. WezTerm
//! honors `modifyOtherKeys` (`CSI > 4 ; 2 m`) by default, while its kitty
//! keyboard protocol support is opt-in (`enable_kitty_keyboard = true`).
//!
//! This reader replaces `crossterm::event::EventStream` with a small decoder
//! that understands both encodings and converts them to the same crossterm
//! `Event` values yeehaw's elements already match against.

use {
    crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    std::{
        fs::File,
        io,
        os::fd::{AsRawFd, RawFd},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread::{self, JoinHandle},
        time::Duration,
    },
    tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver},
};

/// Poll timeout so the reader notices shutdown promptly and flushes a lone ESC.
const POLL_TIMEOUT_MS: i32 = 25;

/// Reads terminal input on a background thread and yields crossterm events.
pub(crate) struct EventReader {
    rx: UnboundedReceiver<Event>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl EventReader {
    pub(crate) fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let join = thread::spawn(move || {
            let _ = read_loop(&stop_thread, |event| {
                let _ = tx.send(event);
            });
        });
        Self {
            rx,
            stop,
            join: Some(join),
        }
    }

    pub(crate) async fn next(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

impl Drop for EventReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct InputFd {
    fd: RawFd,
    _fallback: Option<File>,
}

fn open_input() -> io::Result<InputFd> {
    // Match crossterm: read stdin when it is a tty, otherwise /dev/tty.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
        return Ok(InputFd {
            fd: libc::STDIN_FILENO,
            _fallback: None,
        });
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")?;
    let fd = file.as_raw_fd();
    Ok(InputFd {
        fd,
        _fallback: Some(file),
    })
}

fn read_loop(stop: &AtomicBool, mut emit: impl FnMut(Event)) -> io::Result<()> {
    let input = open_input()?;
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 1024];
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut pollfd = libc::pollfd {
            fd: input.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, POLL_TIMEOUT_MS) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if ready == 0 {
            decoder.flush_timeout(&mut emit);
            continue;
        }
        if pollfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
            && pollfd.revents & libc::POLLIN == 0
        {
            return Ok(());
        }
        let n = unsafe { libc::read(input.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Ok(());
        }
        let n = n as usize;
        decoder.push(&buf[..n], &mut emit);
    }
}

/// Incremental decoder for xterm/kitty input sequences.
#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
    /// Timestamp of the read that left an incomplete sequence pending, used to
    /// turn a lone ESC into the Esc key after a short quiet period.
    pending_since: Option<std::time::Instant>,
}

impl Decoder {
    fn push(&mut self, bytes: &[u8], emit: &mut impl FnMut(Event)) {
        self.pending.extend_from_slice(bytes);
        self.drain(emit);
        self.pending_since =
            if self.pending.is_empty() { None } else { Some(std::time::Instant::now()) };
    }

    fn drain(&mut self, emit: &mut impl FnMut(Event)) {
        loop {
            match parse_one(&self.pending) {
                Parsed::Complete(event, consumed) => {
                    self.pending.drain(..consumed);
                    emit(event);
                }
                Parsed::Ignore(consumed) => {
                    self.pending.drain(..consumed);
                }
                Parsed::Incomplete => return,
                Parsed::Invalid => {
                    // Match crossterm's parser: drop the malformed buffer.
                    self.pending.clear();
                    return;
                }
            }
        }
    }

    /// If a partial sequence remains after the terminal went quiet, honor the
    /// lone-ESC case instead of holding the key forever.
    fn flush_timeout(&mut self, emit: &mut impl FnMut(Event)) {
        if self.pending.is_empty() {
            return;
        }
        let quiet_for = self
            .pending_since
            .map(|since| since.elapsed())
            .unwrap_or_default();
        if quiet_for < Duration::from_millis(20) {
            return;
        }
        if self.pending[0] == 0x1b {
            if self.pending.len() == 1 {
                self.pending.clear();
                emit(key(KeyCode::Esc, KeyModifiers::NONE));
            } else {
                // Malformed or split sequence: try to consume the ESC as a key
                // so the user is not stuck.
                self.pending.drain(..1);
                emit(key(KeyCode::Esc, KeyModifiers::NONE));
                self.drain(emit);
            }
            self.pending_since = None;
        }
    }
}

enum Parsed {
    Complete(Event, usize),
    Ignore(usize),
    Incomplete,
    Invalid,
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

fn parse_modifiers(mask: u32) -> KeyModifiers {
    let mask = mask.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if mask & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if mask & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if mask & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    if mask & 8 != 0 {
        modifiers |= KeyModifiers::SUPER;
    }
    if mask & 16 != 0 {
        modifiers |= KeyModifiers::HYPER;
    }
    if mask & 32 != 0 {
        modifiers |= KeyModifiers::META;
    }
    modifiers
}

/// Legacy printable chars carry SHIFT iff the character is uppercase, matching
/// crossterm's `KeyEvent::normalize_case`.
fn plain_char(c: char) -> Event {
    let modifiers = if c.is_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
    key(KeyCode::Char(c), modifiers)
}

fn parse_one(b: &[u8]) -> Parsed {
    if b.is_empty() {
        return Parsed::Incomplete;
    }
    match b[0] {
        0x1b => parse_escape(b),
        b'\t' => Parsed::Complete(key(KeyCode::Tab, KeyModifiers::NONE), 1),
        b'\r' => Parsed::Complete(key(KeyCode::Enter, KeyModifiers::NONE), 1),
        // Raw mode disables the terminal's LF -> CR translation, so 0x0A is
        // Ctrl+J rather than Enter.
        b'\n' => Parsed::Complete(key(KeyCode::Char('j'), KeyModifiers::CONTROL), 1),
        0x7f => Parsed::Complete(key(KeyCode::Backspace, KeyModifiers::NONE), 1),
        0x00 => Parsed::Complete(key(KeyCode::Char(' '), KeyModifiers::CONTROL), 1),
        c @ 0x01..=0x1a => Parsed::Complete(
            key(KeyCode::Char((c - 1 + b'a') as char), KeyModifiers::CONTROL),
            1,
        ),
        c @ 0x1c..=0x1f => Parsed::Complete(
            key(
                KeyCode::Char((c - 0x1c + b'4') as char),
                KeyModifiers::CONTROL,
            ),
            1,
        ),
        0x20..=0x7e => Parsed::Complete(plain_char(b[0] as char), 1),
        _ => {
            // UTF-8 multibyte char.
            let expected = match b[0] {
                0x80..=0xbf => return Parsed::Invalid,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return Parsed::Invalid,
            };
            if b.len() < expected {
                return Parsed::Incomplete;
            }
            match std::str::from_utf8(&b[..expected]) {
                Ok(s) => match s.chars().next() {
                    Some(c) => Parsed::Complete(plain_char(c), expected),
                    None => Parsed::Invalid,
                },
                Err(_) => Parsed::Invalid,
            }
        }
    }
}

fn parse_escape(b: &[u8]) -> Parsed {
    if b.len() == 1 {
        return Parsed::Incomplete;
    }
    match b[1] {
        b'[' => parse_csi(b),
        b'O' => parse_ss3(b),
        0x1b => Parsed::Complete(key(KeyCode::Esc, KeyModifiers::NONE), 1),
        _ => {
            // crossterm parses the rest as a normal event and adds ALT.
            match parse_one(&b[1..]) {
                Parsed::Complete(Event::Key(mut key_ev), consumed) => {
                    key_ev.modifiers |= KeyModifiers::ALT;
                    Parsed::Complete(Event::Key(key_ev), 1 + consumed)
                }
                Parsed::Complete(event, consumed) => Parsed::Complete(event, 1 + consumed),
                Parsed::Ignore(consumed) => Parsed::Ignore(1 + consumed),
                Parsed::Incomplete => Parsed::Incomplete,
                Parsed::Invalid => Parsed::Invalid,
            }
        }
    }
}

fn parse_ss3(b: &[u8]) -> Parsed {
    if b.len() < 3 {
        return Parsed::Incomplete;
    }
    let code = match b[2] {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        val @ b'P'..=b'S' => KeyCode::F(1 + val - b'P'),
        _ => return Parsed::Invalid,
    };
    Parsed::Complete(key(code, KeyModifiers::NONE), 3)
}

fn parse_csi(b: &[u8]) -> Parsed {
    // b = ESC [ ...
    let mut idx = 2;
    while idx < b.len() {
        let byte = b[idx];
        if (0x40..=0x7e).contains(&byte) {
            break;
        }
        if !(0x20..=0x3f).contains(&byte) {
            return Parsed::Invalid;
        }
        idx += 1;
    }
    if idx >= b.len() {
        return Parsed::Incomplete;
    }
    let params = &b[2..idx];
    let final_byte = b[idx];

    // X10 mouse: ESC [ M followed by three raw bytes.
    if final_byte == b'M' && params.is_empty() {
        if b.len() < idx + 4 {
            return Parsed::Incomplete;
        }
        let cb = b[idx + 1].saturating_sub(32);
        let cx = b[idx + 2].saturating_sub(32);
        let cy = b[idx + 3].saturating_sub(32);
        if let Some(event) = mouse_event(cb as u16, cx as u16, cy as u16, true) {
            return Parsed::Complete(event, idx + 4);
        }
        return Parsed::Ignore(idx + 4);
    }

    match parse_csi_inner(params, final_byte) {
        Some(CsiResult::Event(event)) => Parsed::Complete(event, idx + 1),
        Some(CsiResult::Ignore) => Parsed::Ignore(idx + 1),
        None => Parsed::Invalid,
    }
}

enum CsiResult {
    Event(Event),
    Ignore,
}

fn parse_csi_inner(params: &[u8], final_byte: u8) -> Option<CsiResult> {
    let params_str = std::str::from_utf8(params).ok()?;
    // SGR mouse: CSI < Cb ; Cx ; Cy M/m.
    if let Some(rest) = params_str.strip_prefix('<') {
        if final_byte != b'M' && final_byte != b'm' {
            return None;
        }
        let mut numbers = rest.split(';');
        let cb: u16 = numbers.next()?.parse().ok()?;
        let cx: u16 = numbers.next()?.parse().ok()?;
        let cy: u16 = numbers.next()?.parse().ok()?;
        let pressed = final_byte == b'M';
        let event = mouse_event(cb, cx, cy, pressed)?;
        return Some(CsiResult::Event(event));
    }

    if params_str.is_empty() {
        let code = match final_byte {
            b'A' => KeyCode::Up,
            b'B' => KeyCode::Down,
            b'C' => KeyCode::Right,
            b'D' => KeyCode::Left,
            b'H' => KeyCode::Home,
            b'F' => KeyCode::End,
            b'Z' => return Some(CsiResult::Event(key(KeyCode::BackTab, KeyModifiers::SHIFT))),
            b'P' => KeyCode::F(1),
            b'Q' => KeyCode::F(2),
            b'R' => KeyCode::F(3),
            b'S' => KeyCode::F(4),
            b'I' | b'O' => return Some(CsiResult::Ignore),
            _ => return None,
        };
        return Some(CsiResult::Event(key(code, KeyModifiers::NONE)));
    }

    let parts: Vec<&str> = params_str.split(';').collect();
    match final_byte {
        b'~' => {
            let first: u32 = parts.first()?.split(':').next()?.parse().ok()?;
            if first == 27 {
                // xterm modifyOtherKeys: CSI 27 ; modifiers ; codepoint ~.
                let modifier_mask: u32 = parts.get(1)?.split(':').next()?.parse().ok()?;
                let codepoint: u32 = parts.get(2)?.split(':').next()?.parse().ok()?;
                let modifiers = parse_modifiers(modifier_mask);
                let event = kitty_key(codepoint, modifiers)?;
                return Some(CsiResult::Event(event));
            }
            if first == 200 {
                // Bracketed paste marker; crossterm's bracketed-paste feature is
                // not enabled in yeehaw, so ignore stray markers.
                return Some(CsiResult::Ignore);
            }
            let modifier_mask = parts
                .get(1)
                .and_then(|p| p.split(':').next())
                .and_then(|p| p.parse::<u32>().ok())
                .unwrap_or(1);
            let modifiers = parse_modifiers(modifier_mask);
            let code = match first {
                1 | 7 => KeyCode::Home,
                2 => KeyCode::Insert,
                3 => KeyCode::Delete,
                4 | 8 => KeyCode::End,
                5 => KeyCode::PageUp,
                6 => KeyCode::PageDown,
                v @ 11..=15 => KeyCode::F((v - 10) as u8),
                v @ 17..=21 => KeyCode::F((v - 11) as u8),
                v @ 23..=26 => KeyCode::F((v - 12) as u8),
                v @ 28..=29 => KeyCode::F((v - 15) as u8),
                v @ 31..=34 => KeyCode::F((v - 17) as u8),
                _ => return None,
            };
            Some(CsiResult::Event(key(code, modifiers)))
        }
        b'u' => {
            let codepoint: u32 = parts.first()?.split(':').next()?.parse().ok()?;
            let modifier_mask = parts
                .get(1)
                .and_then(|p| p.split(':').next())
                .and_then(|p| p.parse::<u32>().ok())
                .unwrap_or(1);
            let modifiers = parse_modifiers(modifier_mask);
            let event = kitty_key(codepoint, modifiers)?;
            Some(CsiResult::Event(event))
        }
        b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'P' | b'Q' | b'R' | b'S' => {
            let modifier_mask = parts
                .get(1)
                .and_then(|p| p.split(':').next())
                .and_then(|p| p.parse::<u32>().ok())
                .unwrap_or(1);
            let modifiers = parse_modifiers(modifier_mask);
            let code = match final_byte {
                b'A' => KeyCode::Up,
                b'B' => KeyCode::Down,
                b'C' => KeyCode::Right,
                b'D' => KeyCode::Left,
                b'H' => KeyCode::Home,
                b'F' => KeyCode::End,
                b'P' => KeyCode::F(1),
                b'Q' => KeyCode::F(2),
                b'R' => KeyCode::F(3),
                b'S' => KeyCode::F(4),
                _ => unreachable!(),
            };
            Some(CsiResult::Event(key(code, modifiers)))
        }
        b'M' => {
            // rxvt mouse: CSI Cb ; Cx ; Cy M.
            let cb: u16 = parts.first()?.parse().ok()?;
            let cx: u16 = parts.get(1)?.parse().ok()?;
            let cy: u16 = parts.get(2)?.parse().ok()?;
            let cb = cb.saturating_sub(32);
            let event = mouse_event(cb, cx, cy, true)?;
            Some(CsiResult::Event(event))
        }
        _ => None,
    }
}

/// Map a kitty / fixterms / modifyOtherKeys codepoint + modifiers to a key
/// event.
fn kitty_key(codepoint: u32, modifiers: KeyModifiers) -> Option<Event> {
    let code = match codepoint {
        27 => KeyCode::Esc,
        13 => KeyCode::Enter,
        9 => {
            if modifiers.contains(KeyModifiers::SHIFT) {
                KeyCode::BackTab
            } else {
                KeyCode::Tab
            }
        }
        127 => KeyCode::Backspace,
        // Kitty functional key codepoints.
        57348 => KeyCode::Insert,
        57349 => KeyCode::Delete,
        57350 => KeyCode::Left,
        57351 => KeyCode::Right,
        57352 => KeyCode::Up,
        57353 => KeyCode::Down,
        57354 => KeyCode::PageUp,
        57355 => KeyCode::PageDown,
        57356 => KeyCode::Home,
        57357 => KeyCode::End,
        57364..=57375 => KeyCode::F((codepoint - 57364 + 1) as u8),
        c => KeyCode::Char(char::from_u32(c)?),
    };
    Some(key(code, modifiers))
}

fn mouse_modifiers(cb: u16) -> KeyModifiers {
    let mut modifiers = KeyModifiers::empty();
    if cb & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    modifiers
}

/// Build a mouse event from CB and 1-based coordinates, mirroring
/// crossterm's `parse_cb` + SGR button-release conversion.
fn mouse_event(cb: u16, cx: u16, cy: u16, pressed: bool) -> Option<Event> {
    let button_number = (cb & 0b11) | ((cb & 0b1100_0000) >> 4);
    let dragging = cb & 0b0010_0000 != 0;
    let mut kind = match (button_number, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    // In SGR mode a lowercase `m` marks release; the CB may carry either the
    // released button or 3 (release with unknown button).
    if !pressed {
        if let MouseEventKind::Down(button) = kind {
            kind = MouseEventKind::Up(button);
        }
    }
    Some(Event::Mouse(MouseEvent {
        kind,
        column: cx.saturating_sub(1),
        row: cy.saturating_sub(1),
        modifiers: mouse_modifiers(cb),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(input: &[u8]) -> Vec<Event> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.push(input, &mut |event| events.push(event));
        events
    }

    fn assert_key(input: &[u8], code: KeyCode, modifiers: KeyModifiers) {
        let events = decode(input);
        assert_eq!(events.len(), 1, "input {input:?}");
        match &events[0] {
            Event::Key(key_event) => {
                assert_eq!(key_event.code, code, "input {input:?}");
                assert_eq!(key_event.modifiers, modifiers, "input {input:?}");
            }
            other => panic!("expected key event for {input:?}, got {other:?}"),
        }
    }

    #[test]
    fn decodes_legacy_keys() {
        assert_key(b"a", KeyCode::Char('a'), KeyModifiers::NONE);
        assert_key(b"A", KeyCode::Char('A'), KeyModifiers::SHIFT);
        assert_key(b"\t", KeyCode::Tab, KeyModifiers::NONE);
        assert_key(b"\r", KeyCode::Enter, KeyModifiers::NONE);
        // Raw mode: 0x0A is Ctrl+J, not Enter.
        assert_key(b"\n", KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert_key(b"\x0f", KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_key(b"\x7f", KeyCode::Backspace, KeyModifiers::NONE);
        assert_key(b"\x1b[A", KeyCode::Up, KeyModifiers::NONE);
        assert_key(b"\x1b[Z", KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_key(b"\x1b\r", KeyCode::Enter, KeyModifiers::ALT);
        assert_key(b"\x1ba", KeyCode::Char('a'), KeyModifiers::ALT);
    }

    #[test]
    fn decodes_modify_other_keys_ctrl_i_and_o() {
        // WezTerm with modifyOtherKeys=2 sends CSI 27 ; mods ; codepoint ~.
        assert_key(b"\x1b[27;5;105~", KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_key(b"\x1b[27;5;111~", KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_key(b"\x1b[27;5;99~", KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_key(b"\x1b[27;5;13~", KeyCode::Enter, KeyModifiers::CONTROL);
        assert_key(
            b"\x1b[27;6;73~",
            KeyCode::Char('I'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_key(b"\x1b[27;2;9~", KeyCode::BackTab, KeyModifiers::SHIFT);
    }

    #[test]
    fn decodes_kitty_csi_u() {
        assert_key(b"\x1b[105;5u", KeyCode::Char('i'), KeyModifiers::CONTROL);
        assert_key(b"\x1b[111;5u", KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_key(
            b"\x1b[105;6u",
            KeyCode::Char('i'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        assert_key(b"\x1b[9;2u", KeyCode::BackTab, KeyModifiers::SHIFT);
    }

    #[test]
    fn decodes_modified_legacy_csi() {
        assert_key(b"\x1b[1;5A", KeyCode::Up, KeyModifiers::CONTROL);
        assert_key(b"\x1b[5~", KeyCode::PageUp, KeyModifiers::NONE);
        assert_key(b"\x1b[6;2~", KeyCode::PageDown, KeyModifiers::SHIFT);
    }

    #[test]
    fn handles_sequences_split_across_reads() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.push(b"\x1b[27;5;", &mut |event| events.push(event));
        assert!(events.is_empty());
        decoder.push(b"105~", &mut |event| events.push(event));
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Key(key_event) => {
                assert_eq!(key_event.code, KeyCode::Char('i'));
                assert_eq!(key_event.modifiers, KeyModifiers::CONTROL);
            }
            other => panic!("expected key event, got {other:?}"),
        }
    }

    #[test]
    fn decodes_sgr_mouse() {
        let events = decode(b"\x1b[<0;10;20M");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Mouse(mouse) => {
                assert_eq!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
                assert_eq!(mouse.column, 9);
                assert_eq!(mouse.row, 19);
                assert_eq!(mouse.modifiers, KeyModifiers::NONE);
            }
            other => panic!("expected mouse event, got {other:?}"),
        }

        // SGR release: visual_terminal/yeehaw use cb=3 with lowercase m.
        let events = decode(b"\x1b[<3;10;20m");
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Mouse(mouse) => {
                assert_eq!(mouse.kind, MouseEventKind::Up(MouseButton::Left));
                assert_eq!(mouse.column, 9);
                assert_eq!(mouse.row, 19);
            }
            other => panic!("expected mouse event, got {other:?}"),
        }
    }

    #[test]
    fn flushes_lone_escape_after_timeout() {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        decoder.push(b"\x1b", &mut |event| events.push(event));
        assert!(events.is_empty());
        decoder.pending_since = Some(std::time::Instant::now() - Duration::from_millis(50));
        decoder.flush_timeout(&mut |event| events.push(event));
        assert_eq!(events.len(), 1);
        match &events[0] {
            Event::Key(key_event) => {
                assert_eq!(key_event.code, KeyCode::Esc);
                assert_eq!(key_event.modifiers, KeyModifiers::NONE);
            }
            other => panic!("expected Esc, got {other:?}"),
        }
    }

    #[test]
    fn drops_invalid_sequence() {
        // Unknown CSI sequences must not leak their bytes as typed chars.
        let events = decode(b"\x1b[?62;1c");
        assert!(events.is_empty(), "got {events:?}");
    }
}
