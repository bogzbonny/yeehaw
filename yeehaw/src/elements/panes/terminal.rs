/// Original inspiration for this element taken from:
/// https:///github.com/a-kenji/tui-term/blob/development/examples/smux.rs
/// (MIT LICENSE)
use {
    crate::*,
    compact_str::CompactString,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind},
    portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize},
    std::{
        io::{BufWriter, Read, Write},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, RwLock,
        },
    },
    tokio::task::spawn_blocking,
};

// TODO graceful shutdown of tokio tasks

#[derive(Clone)]
pub struct TerminalPane {
    pub pane: Pane,
    pub parser: Arc<RwLock<vt100_yh::Parser>>,
    pub master_pty: Rc<RefCell<Box<dyn MasterPty>>>,
    pub writer: Rc<RefCell<BufWriter<Box<dyn Write + std::marker::Send>>>>,
    pub disable_cursor: Rc<RefCell<bool>>,
    pub cursor: Rc<RefCell<DrawCh>>,

    /// previous draw by the terminal
    pub prev_draw: Rc<RefCell<Vec<DrawChPos>>>,

    pub pty_killer: Rc<RefCell<Box<dyn ChildKiller>>>,

    /// Whether the spawned process is still running. Flipped false by the
    /// waiter task once the child exits, so an embedder can detect the process
    /// ending without watching the destruct event (which only reaches this pane
    /// while it is focused).
    pub child_alive: Arc<AtomicBool>,
}

#[yeehaw_derive::impl_pane_basics_from(pane)]
impl TerminalPane {
    pub const KIND: &'static str = "terminal_pane";

    pub fn new(ctx: &Context) -> Result<Self, Error> {
        let cwd = std::env::current_dir()?;
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.cwd(cwd);
        Self::new_with_builder(ctx, cmd)
    }

    pub fn new_with_builder(ctx: &Context, cmd: CommandBuilder) -> Result<Self, Error> {
        // need this as the pty will not open if the size is 0
        let size = Size::new(10, 10);

        let pane = Pane::new(ctx, Self::KIND);

        let pty_system = native_pty_system();
        let pty_pair = pty_system.openpty(PtySize {
            rows: size.height,
            cols: size.width,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let parser = Arc::new(RwLock::new(vt100_yh::Parser::new(
            size.height,
            size.width,
            1000,
        )));

        let mut child = pty_pair.slave.spawn_command(cmd)?;
        let killer = child.clone_killer();
        let child_alive = Arc::new(AtomicBool::new(true));
        let child_alive_for_wait = child_alive.clone();
        let ev_tx_ = ctx.ev_tx.clone();
        let n = Self::custom_destruct_event_name(pane.id());
        spawn_blocking(move || {
            // ignore exit status
            // NOTE this wait can be killed by the killer
            let _ = child.wait();
            child_alive_for_wait.store(false, Ordering::SeqCst);
            drop(pty_pair.slave);

            // here blocking send will generate an error if the
            // TUI is closed by the time this send is called, which
            // is not a problem, so ignore this error.
            let _ = ev_tx_.blocking_send(Event::Custom(n, Vec::with_capacity(0)));
        });

        let mut reader = pty_pair.master.try_clone_reader()?;
        let parser_ = parser.clone();

        spawn_blocking(move || {
            let mut processed_buf = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let size = reader.read(&mut buf)?;
                if size == 0 {
                    //killer_.kill().unwrap();
                    break;
                }
                processed_buf.extend_from_slice(&buf[..size]);
                let Ok(mut parser) = parser_.write() else {
                    log_err!("error getting vt100_yh parser");
                    break;
                };
                parser.process(&processed_buf);

                // Clear the processed portion of the buffer
                processed_buf.clear();
            }
            Ok::<(), Error>(())
        });

        // NOTE can only take the writer once
        let writer = BufWriter::new(pty_pair.master.take_writer()?);

        let cur = DrawCh::new(
            ChPlus::Transparent,
            Style::default().with_fg(Color::BLACK).with_bg(Color::WHITE),
        );

        let out = Self {
            pane,
            parser,
            master_pty: Rc::new(RefCell::new(pty_pair.master)),
            writer: Rc::new(RefCell::new(writer)),
            disable_cursor: Rc::new(RefCell::new(false)),
            cursor: Rc::new(RefCell::new(cur)),
            prev_draw: Rc::new(RefCell::new(Vec::new())),
            pty_killer: Rc::new(RefCell::new(killer)),
            child_alive,
        };
        out.pane
            .set_focused_receivable_events(out.focused_rec_evs());
        out.pane.set_always_receivable_events(out.always_rec_evs());
        Ok(out)
    }

    pub fn focused_rec_evs(&self) -> ReceivableEvents {
        vec![(KeyPossibility::Anything.into())].into()
    }

    pub fn always_rec_evs(&self) -> ReceivableEvents {
        vec![(ReceivableEvent::Custom(Self::custom_destruct_event_name(self.id())))].into()
    }

    pub fn custom_destruct_event_name(id: ElementID) -> String {
        format!("destruct_{id}")
    }

    pub fn disable_cursor(&self) {
        *self.disable_cursor.borrow_mut() = true;
    }

    /// Whether the spawned process is still running.
    pub fn is_alive(&self) -> bool {
        self.child_alive.load(Ordering::SeqCst)
    }

    pub fn execute_command<S: Into<String>>(&self, cmd: S) {
        for ch in cmd.into().chars() {
            let key_ev = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::empty());
            let _ = self.handle_pane_key_event(&key_ev);
        }
        let key_ev = KeyEvent::new(KeyCode::Enter, KeyModifiers::empty());
        let _ = self.handle_pane_key_event(&key_ev);
    }

    pub fn set_env<S: Into<String>, S2: Into<String>>(&self, key: S, val: S2) {
        let key = key.into();
        let val = val.into();
        let cmd = format!("export {}={}", key, val);
        self.execute_command(cmd);
    }

    pub fn resize_pty(&self, dr: &DrawRegion) {
        let Ok(mut parser) = self.parser.write() else {
            log_err!("TerminalPane: failed to write to parser");
            return;
        };
        parser.screen_mut().set_size(dr.size.height, dr.size.width);
        if let Err(e) = self.master_pty.borrow().resize(PtySize {
            rows: dr.size.height,
            cols: dr.size.width,
            pixel_width: 0,
            pixel_height: 0,
        }) {
            log_err!("TerminalPane: failed to resize pty: {}", e);
        }
    }

    pub fn handle_pane_mouse_event(&self, mouse: &MouseEvent) -> bool {
        let parser = match self.parser.read() {
            Ok(parser) => parser,
            Err(e) => {
                log_err!("TerminalPane: failed to read parser: {}", e);
                return false;
            }
        };
        let screen = parser.screen();
        // The child has not enabled mouse reporting: capture the event but
        // write nothing, so it never sees unrequested mouse reports.
        if screen.mouse_protocol_mode() == vt100_yh::MouseProtocolMode::None {
            return true;
        }
        // Encode in whichever protocol the child negotiated (DECSET 1006, 1005,
        // or the classic X10 encoding).
        let input_bz = match screen.mouse_protocol_encoding() {
            vt100_yh::MouseProtocolEncoding::Sgr => create_csi_sgr_mouse(mouse),
            vt100_yh::MouseProtocolEncoding::Utf8 => create_csi_utf8_mouse(mouse),
            vt100_yh::MouseProtocolEncoding::Default => create_csi_x10_mouse(mouse),
        };
        if self.writer.borrow_mut().write_all(&input_bz).is_err() {
            return false;
        }
        if self.writer.borrow_mut().flush().is_err() {
            return false;
        }
        true
    }

    pub fn handle_pane_key_event(&self, key: &KeyEvent) -> bool {
        let input_bz = match key.code {
            KeyCode::Char(ch) => {
                let mut send = vec![ch as u8];
                let upper = ch.to_ascii_uppercase();
                if key.modifiers == KeyModifiers::CONTROL {
                    match upper {
                        // https:///github.com/fyne-io/terminal/blob/master/input.go
                        // https:///gist.github.com/ConnerWill/d4b6c776b509add763e17f9f113fd25b
                        '2' | '@' | ' ' => send = vec![0],
                        '3' | '[' => send = vec![27],
                        '4' | '\\' => send = vec![28],
                        '5' | ']' => send = vec![29],
                        '6' | '^' => send = vec![30],
                        '7' | '-' | '_' => send = vec![31],
                        char if ('A'..='_').contains(&char) => {
                            // Since A == 65,
                            // we can safely subtract 64 to get the corresponding control character
                            let ascii_val = char as u8;
                            let ascii_to_send = ascii_val - 64;
                            send = vec![ascii_to_send];
                        }
                        _ => {}
                    }
                }
                send
            }

            #[cfg(unix)]
            KeyCode::Enter => vec![b'\r'],
            #[cfg(windows)]
            KeyCode::Enter => vec![b'\r', b'\n'],

            //KeyCode::Backspace => vec![8],
            // 0x7F is the ASCII code for delete, but seems to work as backspace for crossterm
            // TODO possibly use 8 for windows?
            KeyCode::Backspace => vec![0x7F],

            KeyCode::Left => vec![27, 91, 68],
            KeyCode::Right => vec![27, 91, 67],
            KeyCode::Up => vec![27, 91, 65],
            KeyCode::Down => vec![27, 91, 66],
            KeyCode::Tab => vec![9],
            KeyCode::Home => vec![27, 91, 72],
            KeyCode::End => vec![27, 91, 70],
            KeyCode::PageUp => vec![27, 91, 53, 126],
            KeyCode::PageDown => vec![27, 91, 54, 126],
            KeyCode::BackTab => vec![27, 91, 90],
            KeyCode::Delete => vec![27, 91, 51, 126],
            KeyCode::Insert => vec![27, 91, 50, 126],
            KeyCode::Esc => vec![27],
            _ => return true, // ignore key but still capture
        };

        // if there is an error here, the pty has been closed, therefor do not capture the event. this
        // could happen in the split second between the pty being closed and the exit event being
        // received by this terminal pane.
        if self.writer.borrow_mut().write_all(&input_bz).is_err() {
            return false;
        }
        if self.writer.borrow_mut().flush().is_err() {
            return false;
        }
        true
    }
}

#[yeehaw_derive::impl_element_from(pane)]
impl Element for TerminalPane {
    fn receive_event(&self, _: &Context, ev: Event) -> (bool, EventResponses) {
        let (captured, resps) = match ev {
            Event::KeyCombo(ref keys) => {
                let captured = self.handle_pane_key_event(&keys[0]);
                (captured, EventResponses::default())
            }
            Event::Mouse(ref mouse) => {
                let captured = self.handle_pane_mouse_event(mouse);
                (captured, EventResponses::default())
            }
            Event::Resize => {
                // resize will be handled in the drawing function
                (false, EventResponses::default())
            }
            Event::Exit => {
                // this will error is the pty_killer has already been killed
                // ignore the error
                let _ = self.pty_killer.borrow_mut().kill();
                (false, EventResponses::default())
            }
            Event::Custom(name, _) => {
                if name == Self::custom_destruct_event_name(self.id()) {
                    (true, EventResponse::Destruct.into())
                } else {
                    (false, EventResponses::default())
                }
            }
            _ => (false, EventResponses::default()),
        };

        (captured, resps)
    }
    fn drawing(&self, _: &Context, dr: &DrawRegion, force_update: bool) -> Vec<DrawUpdate> {
        let mp_size = self.master_pty.borrow().get_size();
        let resize = if let Ok(mp_size) = mp_size {
            mp_size.rows != dr.size.height || mp_size.cols != dr.size.width
        } else {
            true
        };
        if resize {
            self.resize_pty(dr);
        }

        let mut out = Vec::with_capacity(dr.size.width as usize * dr.size.height as usize);

        let Ok(mut sc) = self.parser.write() else {
            log_err!("TerminalPane: failed to read parser");
            return Vec::new();
        };
        let screen = sc.screen_mut();

        if !screen.is_dirty() {
            return Vec::new();
        }

        let mut dirty = force_update;
        let mut prev_draw_i = 0;
        let grid = screen.grid();
        let mut prev_draw = self.prev_draw.borrow_mut();
        for (y, row) in grid.visible_rows().enumerate() {
            if y > dr.size.height as usize {
                break;
            }
            for (x, screen_cell) in row.cells().enumerate() {
                if x > dr.size.width as usize {
                    break;
                }

                let fg = screen_cell.fgcolor();
                let bg = screen_cell.bgcolor();
                let ul = screen_cell.ulcolor();
                let ch = if screen_cell.has_contents() {
                    ChPlus::Str(CompactString::new(screen_cell.contents()))
                } else {
                    ChPlus::Char(' ')
                };
                let fg: Color = fg.into();
                let bg: Color = bg.into();
                let ul: Color = ul.into();
                let mut sty = Style::default()
                    .with_fg(fg)
                    .with_bg(bg)
                    .with_underline_color(ul);
                if screen_cell.bold() {
                    sty.attr.bold = true;
                }
                if screen_cell.italic() {
                    sty.attr.italic = true;
                }
                if screen_cell.underline() {
                    sty.attr.underlined = true;
                }
                if screen_cell.inverse() {
                    sty.attr.reverse = true;
                }
                let ch_out = DrawChPos {
                    ch: DrawCh::new(ch, sty),
                    x: x as u16,
                    y: y as u16,
                };
                if let Some(prev_ch) = prev_draw.get_mut(prev_draw_i) {
                    if prev_ch != &ch_out {
                        *prev_ch = ch_out.clone();
                        dirty = true;
                    }
                } else {
                    if prev_draw_i == out.len() {
                        // exact len so can push to final element
                        prev_draw.push(ch_out.clone());
                    }
                    dirty = true;
                }
                prev_draw_i += 1;
                out.push(ch_out);
            }
        }

        let hide_cursor = screen.hide_cursor();
        if !*self.disable_cursor.borrow() && !hide_cursor {
            let (y, x) = screen.cursor_position();
            out.push(DrawChPos {
                ch: self.cursor.borrow().clone(),
                x,
                y,
            });
        }

        // everything will be written so can set to clean
        screen.set_dirty(false);

        if dirty {
            //debug!("terminal dirty, prev_draw len: {}", prev_draw.len());
            DrawUpdate::update(out).into()
        } else {
            //debug!("terminal clean, prev_draw len: {}", prev_draw.len());
            Vec::new()
        }
    }
}

// this function takes a MouseEvent and returns the bytes that represent the mouse input.
pub fn create_csi_sgr_mouse(ev: &MouseEvent) -> Vec<u8> {
    let mut kind = ev.kind;
    let modifiers = ev.modifiers;

    // shenanigans because up buttons aren't encoded
    let is_up = matches!(kind, MouseEventKind::Up(_));
    if is_up {
        kind = match kind {
            MouseEventKind::Up(button) => MouseEventKind::Down(button),
            _ => kind,
        };
    }

    let cb = create_cb(kind, modifiers);
    let cx = ev.column + 1;
    let cy = ev.row + 1;

    let out = format!(
        "\x1B[<{};{};{}{}",
        cb,
        cx,
        cy,
        if is_up { "m" } else { "M" }
    );
    out.into_bytes()
}

/// Encode a mouse event in the classic X10 protocol: `CSI M` followed by the
/// button and 1-based coordinates, each offset by 32. Coordinates clamp to the
/// protocol's single-byte maximum.
pub fn create_csi_x10_mouse(ev: &MouseEvent) -> Vec<u8> {
    let cb = create_cb(ev.kind, ev.modifiers);
    let cx = (i64::from(ev.column) + 33).clamp(33, 255) as u8;
    let cy = (i64::from(ev.row) + 33).clamp(33, 255) as u8;
    vec![27, b'[', b'M', cb + 32, cx, cy]
}

/// Encode a mouse event in xterm's UTF-8 protocol (DECSET 1005): `CSI M`
/// followed by the button and 1-based coordinates, each offset by 32 and
/// written as UTF-8 so coordinates beyond the X10 range stay addressable.
pub fn create_csi_utf8_mouse(ev: &MouseEvent) -> Vec<u8> {
    let values = [
        u32::from(create_cb(ev.kind, ev.modifiers)) + 32,
        (i64::from(ev.column) + 33).clamp(33, 0x10FFFF) as u32,
        (i64::from(ev.row) + 33).clamp(33, 0x10FFFF) as u32,
    ];
    let mut out = b"\x1B[M".to_vec();
    for value in values {
        let ch = char::from_u32(value).unwrap_or('\u{FFFD}');
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
    out
}

// this function takes a MouseEventKind and KeyModifiers and returns the byte that represents the
// mouse input.
pub fn create_cb(kind: MouseEventKind, modifiers: KeyModifiers) -> u8 {
    let (button_number, dragging) = match kind {
        MouseEventKind::Down(MouseButton::Left) => (0, false),
        MouseEventKind::Down(MouseButton::Middle) => (1, false),
        MouseEventKind::Down(MouseButton::Right) => (2, false),
        MouseEventKind::Drag(MouseButton::Left) => (0, true),
        MouseEventKind::Drag(MouseButton::Middle) => (1, true),
        MouseEventKind::Drag(MouseButton::Right) => (2, true),
        MouseEventKind::Up(MouseButton::Left) => (3, false),
        MouseEventKind::Up(MouseButton::Middle) => (3, false), // don't know if this is correct, crossterm doesn't parse this
        MouseEventKind::Up(MouseButton::Right) => (3, false), // don't know if this is correct, crossterm doesn't parse this
        MouseEventKind::Moved => (3, true),
        MouseEventKind::ScrollUp => (4, false),
        MouseEventKind::ScrollDown => (5, false),
        MouseEventKind::ScrollLeft => (6, false),
        MouseEventKind::ScrollRight => (7, false),
    };

    let mut cb = (button_number & 0b0000_0011) | ((button_number << 4) & 0b1100_0000);
    if dragging {
        cb |= 0b0010_0000;
    }

    if modifiers.contains(KeyModifiers::SHIFT) {
        cb |= 0b0000_0100;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        cb |= 0b0000_1000;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        cb |= 0b0001_0000;
    }

    cb
}
