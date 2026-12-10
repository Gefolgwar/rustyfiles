//! Built-in integrated terminal panel (VS Code-style bottom drawer on `Ctrl+J`).
//!
//! Uses `alacritty_terminal` + Windows ConPTY to run an interactive PowerShell session
//! inside the RustyFiles window, preserving session state when hidden and toggled back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as TermPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::tty::{self, Options as PtyOptions, Shell};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::Palette;

const FONT_FAMILY: &str = "Cascadia Mono";
const FONT_SIZE_PX: f32 = 13.5;
const PAD_X: f32 = 10.0;
const PAD_Y: f32 = 6.0;
pub(crate) const DEFAULT_HEIGHT: f32 = 250.0;
pub(crate) const MIN_HEIGHT: f32 = 120.0;
const HEADER_HEIGHT: f32 = 30.0;

pub(crate) enum TerminalEvent {
    Closed,
    SyncDir,
}

#[derive(Default)]
struct TerminalRegistry(Vec<(WindowId, EntityId, WeakEntity<TerminalPanel>)>);
impl Global for TerminalRegistry {}

fn register_panel(window_id: WindowId, entity: WeakEntity<TerminalPanel>, cx: &mut App) {
    let eid = entity.entity_id();
    let reg = &mut cx.default_global::<TerminalRegistry>().0;
    reg.retain(|(_, id, w)| *id != eid && w.upgrade().is_some());
    reg.push((window_id, eid, entity));
}

fn panel_for_window(window_id: WindowId, window: &Window, cx: &App) -> Option<Entity<TerminalPanel>> {
    let list = &cx.try_global::<TerminalRegistry>()?.0;
    let mut fallback = None;
    for (wid, _, w) in list {
        if *wid != window_id {
            continue;
        }
        if let Some(p) = w.upgrade() {
            if p.read(cx).focus.is_focused(window) {
                return Some(p);
            }
            if fallback.is_none() {
                fallback = Some(p);
            }
        }
    }
    fallback
}

fn is_toggle_terminal_key(k: &Keystroke) -> bool {
    if !k.modifiers.control || k.modifiers.alt || k.modifiers.shift || k.modifiers.platform {
        return false;
    }
    k.key == "j" || rf_win::keys::unshifted_char(0x4A).is_some_and(|ch| ch == k.key)
}

fn is_passthrough_app_chord(k: &Keystroke) -> bool {
    is_toggle_terminal_key(k)
        || (k.key == "f11" && !k.modifiers.modified())
        || (k.modifiers.control && k.modifiers.alt && k.modifiers.shift && !k.modifiers.platform && rf_win::keys::latin_letter_for_key(&k.key) == Some('r'))
}

fn is_pure_character_input(k: &Keystroke, pref: InputPreference) -> bool {
    pref == InputPreference::CharacterInput
        || (k.key_char.is_some() && !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform)
}

/// Installs a global keystroke interceptor so terminal control/navigation/chord keys
/// (`Tab`, `F5`..`F8`, `Ctrl+C`, `Ctrl+L`, `Ctrl+R`, `Backspace`, `Delete`, arrows, etc.)
/// go straight to the focused terminal without triggering file-manager shortcuts, while
/// `Ctrl+J` still toggles the drawer and plain text still flows through `WM_CHAR`/IME.
pub fn init(cx: &mut App) {
    cx.default_global::<TerminalRegistry>();
    cx.intercept_keystrokes(|ev, window, cx| {
        if crate::keymap_editor::capturing(cx).is_some() {
            return;
        }
        if !ev.context_stack.iter().any(|c| c.contains("TerminalPanel")) {
            return;
        }
        if is_passthrough_app_chord(&ev.keystroke) {
            return;
        }
        if is_pure_character_input(&ev.keystroke, ev.input_preference) {
            return;
        }
        let wid = window.window_handle().window_id();
        if let Some(panel) = panel_for_window(wid, window, cx) {
            panel.update(cx, |p, cx| p.handle_control_key(&ev.keystroke, window, cx));
            cx.stop_propagation();
        }
    })
    .detach();
}

#[derive(Clone)]
struct TermEventProxy(UnboundedSender<TermEvent>);

impl EventListener for TermEventProxy {
    fn send_event(&self, event: TermEvent) {
        let _ = self.0.unbounded_send(event);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TermSize {
    cols: usize,
    lines: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

struct Session {
    term: Arc<FairMutex<Term<TermEventProxy>>>,
    sender: EventLoopSender,
    title: Option<String>,
    exited: bool,
    _watcher: Task<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

fn find_shell(dir: &Path) -> (String, Vec<String>, bool) {
    // Prefer PowerShell 7 (`pwsh.exe`) when present, else Windows PowerShell 5.1.
    let pwsh_candidates = [
        std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe")),
        std::env::var_os("ProgramW6432").map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe")),
    ];
    for c in pwsh_candidates.into_iter().flatten() {
        if c.is_file() {
            return (c.to_string_lossy().into_owned(), vec!["-NoLogo".into()], true);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&paths) {
            let cand = p.join("pwsh.exe");
            if cand.is_file() {
                return (cand.to_string_lossy().into_owned(), vec!["-NoLogo".into()], true);
            }
        }
    }

    let ps = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let dir_str = dir.to_string_lossy();
    let mut args = vec!["-NoLogo".to_string()];
    // Windows PowerShell 5.1 treats `[` / `]` in its initial working directory as a wildcard.
    if dir_str.contains(['[', ']']) {
        let escaped = dir_str.replace('\'', "''");
        args.push("-NoExit".into());
        args.push("-Command".into());
        args.push(format!("Set-Location -LiteralPath '{escaped}'"));
    }
    (ps.to_string_lossy().into_owned(), args, false)
}

fn build_pty_options(dir: &Path) -> PtyOptions {
    let valid_dir = if dir.is_dir() {
        dir.to_path_buf()
    } else {
        std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\"))
    };

    let (program, args, _) = find_shell(&valid_dir);

    let mut env = HashMap::new();
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    env.insert("COLORTERM".to_string(), "truecolor".to_string());

    PtyOptions {
        shell: Some(Shell::new(program, args)),
        working_directory: Some(valid_dir),
        drain_on_exit: true,
        env,
        escape_args: true,
    }
}

fn attach_session(
    pty: tty::Pty,
    cols: usize,
    lines: usize,
    window: &mut Window,
    cx: &mut Context<TerminalPanel>,
) -> anyhow::Result<Session> {
    let (tx, mut rx) = unbounded::<TermEvent>();
    let proxy = TermEventProxy(tx);

    let term_cfg = TermConfig {
        scrolling_history: 5000,
        ..Default::default()
    };
    let size = TermSize { cols: cols.max(2), lines: lines.max(1) };
    let term = Arc::new(FairMutex::new(Term::new(term_cfg, &size, proxy.clone())));

    let event_loop = EventLoop::new(term.clone(), proxy, pty, true, false)?;
    let sender = event_loop.channel();
    let _io_thread = event_loop.spawn();

    let watcher = cx.spawn_in(window, async move |this, cx| {
        while let Some(first) = rx.next().await {
            let mut wakeup = false;
            let mut title_update: Option<Option<String>> = None;
            let mut exited = false;
            let mut pty_writes: Vec<String> = Vec::new();
            let mut clip_store: Option<String> = None;

            let mut handle = |ev: TermEvent| match ev {
                TermEvent::Wakeup | TermEvent::MouseCursorDirty => wakeup = true,
                TermEvent::Title(t) => title_update = Some(Some(t)),
                TermEvent::ResetTitle => title_update = Some(None),
                TermEvent::Exit | TermEvent::ChildExit(_) => exited = true,
                TermEvent::PtyWrite(s) => pty_writes.push(s),
                TermEvent::ClipboardStore(_, s) => clip_store = Some(s),
                _ => {}
            };

            handle(first);
            while let Ok(ev) = rx.try_recv() {
                handle(ev);
            }

            let title_changed = title_update.is_some();
            let ok = this
                .update(cx, |panel, cx| {
                    if let Some(sess) = panel.session.as_mut() {
                        for s in pty_writes {
                            let _ = sess.sender.send(Msg::Input(s.into_bytes().into()));
                        }
                        if let Some(t) = title_update {
                            sess.title = t;
                        }
                        if exited {
                            sess.exited = true;
                        }
                    }
                    if let Some(text) = clip_store {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    if exited {
                        cx.emit(TerminalEvent::Closed);
                    } else if wakeup || title_changed {
                        cx.notify();
                    }
                })
                .is_ok();
            if !ok || exited {
                break;
            }
        }
    });

    Ok(Session { term, sender, title: None, exited: false, _watcher: watcher })
}

#[derive(Clone, Copy)]
struct SharedGridMetrics {
    bounds: Bounds<Pixels>,
    cell_w: f32,
    cell_h: f32,
    cols: usize,
    lines: usize,
}

impl Default for SharedGridMetrics {
    fn default() -> Self {
        Self { bounds: Bounds::default(), cell_w: 8.0, cell_h: 18.0, cols: 80, lines: 14 }
    }
}

pub struct TerminalPanel {
    pub focus: FocusHandle,
    dir: PathBuf,
    session: Option<Session>,
    error: Option<String>,
    pending_input: Vec<u8>,
    spawn_gen: u64,
    _spawn_task: Option<Task<()>>,
    metrics: std::rc::Rc<std::cell::Cell<SharedGridMetrics>>,
    selecting: bool,
    selection_started: Option<TermPoint>,
    ime_marked: String,
    window_id: WindowId,
}

impl EventEmitter<TerminalEvent> for TerminalPanel {}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalPanel {
    pub fn new(dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let window_id = window.window_handle().window_id();
        register_panel(window_id, cx.entity().downgrade(), cx);

        let metrics = std::rc::Rc::new(std::cell::Cell::new(SharedGridMetrics::default()));
        let mut panel = Self {
            focus,
            dir: dir.clone(),
            session: None,
            error: None,
            pending_input: Vec::new(),
            spawn_gen: 0,
            _spawn_task: None,
            metrics,
            selecting: false,
            selection_started: None,
            ime_marked: String::new(),
            window_id,
        };
        panel.start_session(dir, window, cx);
        panel
    }

    pub fn start_session(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.dir = dir.clone();
        self.session = None;
        self.error = None;
        self.pending_input.clear();
        self.spawn_gen = self.spawn_gen.wrapping_add(1);
        let generation = self.spawn_gen;
        let m = self.metrics.get();
        let pty_opts = build_pty_options(&dir);
        let window_size = WindowSize {
            num_lines: m.lines.max(1) as u16,
            num_cols: m.cols.max(2) as u16,
            cell_width: m.cell_w.round().max(1.0) as u16,
            cell_height: m.cell_h.round().max(1.0) as u16,
        };
        let work = cx.background_spawn(async move { tty::new(&pty_opts, window_size, 0) });
        self._spawn_task = Some(cx.spawn_in(window, async move |this, cx| {
            let res = work.await;
            let _ = this.update_in(cx, |panel, window, cx| {
                if panel.spawn_gen != generation {
                    return;
                }
                match res {
                    Ok(pty) => {
                        let cur = panel.metrics.get();
                        match attach_session(pty, cur.cols, cur.lines, window, cx) {
                            Ok(sess) => {
                                let buffered = std::mem::take(&mut panel.pending_input);
                                if !buffered.is_empty() {
                                    let _ = sess.sender.send(Msg::Input(buffered.into()));
                                }
                                let _ = sess.sender.send(Msg::Resize(WindowSize {
                                    num_lines: cur.lines.max(1) as u16,
                                    num_cols: cur.cols.max(2) as u16,
                                    cell_width: cur.cell_w.round().max(1.0) as u16,
                                    cell_height: cur.cell_h.round().max(1.0) as u16,
                                }));
                                panel.session = Some(sess);
                            }
                            Err(e) => {
                                log::error!("integrated terminal: {e:#}");
                                panel.error = Some(format!("{e}"));
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("integrated terminal: {e:#}");
                        panel.error = Some(format!("{e}"));
                    }
                }
                panel._spawn_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn navigate_cwd(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if !dir.is_dir() {
            return;
        }
        self.dir = dir.to_path_buf();
        let escaped = dir.to_string_lossy().replace('\'', "''");
        let cmd = format!("Set-Location -LiteralPath '{escaped}'\r");
        self.send_bytes(cmd.into_bytes(), cx);
    }

    fn send_bytes(&mut self, bytes: impl Into<std::borrow::Cow<'static, [u8]>>, cx: &mut Context<Self>) {
        let bytes = bytes.into();
        if let Some(sess) = &self.session {
            {
                let mut term = sess.term.lock();
                if term.grid().display_offset() > 0 {
                    term.scroll_display(Scroll::Bottom);
                }
            }
            let _ = sess.sender.send(Msg::Input(bytes));
            cx.notify();
        } else if self._spawn_task.is_some() {
            self.pending_input.extend_from_slice(&bytes);
        }
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(sess) = &self.session else { return false };
        let text = {
            let mut term = sess.term.lock();
            let text = term.selection_to_string();
            if text.as_ref().is_some_and(|s| !s.is_empty()) {
                term.selection = None;
            }
            text
        };
        if let Some(text) = text.filter(|s| !s.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.notify();
            true
        } else {
            false
        }
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else { return };
        if text.is_empty() {
            return;
        }
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = self.session.as_ref().is_some_and(|s| s.term.lock().mode().contains(TermMode::BRACKETED_PASTE));
        if bracketed {
            let mut bytes = Vec::with_capacity(normalized.len() + 12);
            bytes.extend_from_slice(b"\x1b[200~");
            bytes.extend_from_slice(normalized.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~");
            self.send_bytes(bytes, cx);
        } else {
            self.send_bytes(normalized.into_bytes(), cx);
        }
    }

    fn handle_control_key(&mut self, k: &Keystroke, _window: &mut Window, cx: &mut Context<Self>) {
        let ctrl = k.modifiers.control;
        let alt = k.modifiers.alt;
        let shift = k.modifiers.shift;
        let letter = rf_win::keys::latin_letter_for_key(&k.key);

        // Clipboard shortcuts
        if ctrl && !alt && !k.modifiers.platform {
            if shift && letter == Some('c') {
                self.copy_selection(cx);
                return;
            }
            if letter == Some('c') && !shift {
                if self.copy_selection(cx) {
                    return;
                }
                self.send_bytes(b"\x03".as_slice(), cx);
                return;
            }
            if letter == Some('v') {
                self.paste_clipboard(cx);
                return;
            }
        }
        if shift && !ctrl && !alt && k.key == "insert" {
            self.paste_clipboard(cx);
            return;
        }
        if ctrl && !shift && !alt && k.key == "insert" {
            self.copy_selection(cx);
            return;
        }

        // Scrollback shortcuts
        if shift && !ctrl && !alt {
            match k.key.as_str() {
                "pageup" => {
                    if let Some(s) = &self.session {
                        s.term.lock().scroll_display(Scroll::PageUp);
                        cx.notify();
                    }
                    return;
                }
                "pagedown" => {
                    if let Some(s) = &self.session {
                        s.term.lock().scroll_display(Scroll::PageDown);
                        cx.notify();
                    }
                    return;
                }
                "home" => {
                    if let Some(s) = &self.session {
                        s.term.lock().scroll_display(Scroll::Top);
                        cx.notify();
                    }
                    return;
                }
                "end" => {
                    if let Some(s) = &self.session {
                        s.term.lock().scroll_display(Scroll::Bottom);
                        cx.notify();
                    }
                    return;
                }
                _ => {}
            }
        }

        let app_cursor = self.session.as_ref().is_some_and(|s| s.term.lock().mode().contains(TermMode::APP_CURSOR));
        let xterm_mod = 1u8 + (shift as u8) + ((alt as u8) * 2) + ((ctrl as u8) * 4);

        let seq: Option<Vec<u8>> = match k.key.as_str() {
            "enter" => Some(if alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() }),
            "backspace" => Some(if ctrl {
                b"\x08".to_vec()
            } else if alt {
                b"\x1b\x7f".to_vec()
            } else {
                b"\x7f".to_vec()
            }),
            "tab" => Some(if shift { b"\x1b[Z".to_vec() } else { b"\t".to_vec() }),
            "escape" => Some(b"\x1b".to_vec()),
            "up" | "down" | "right" | "left" | "home" | "end" => {
                let code = match k.key.as_str() {
                    "up" => 'A',
                    "down" => 'B',
                    "right" => 'C',
                    "left" => 'D',
                    "home" => 'H',
                    _ => 'F',
                };
                if xterm_mod == 1 {
                    let prefix = if app_cursor { 'O' } else { '[' };
                    Some(format!("\x1b{prefix}{code}").into_bytes())
                } else {
                    Some(format!("\x1b[1;{xterm_mod}{code}").into_bytes())
                }
            }
            "insert" | "delete" | "pageup" | "pagedown" => {
                let n = match k.key.as_str() {
                    "insert" => 2,
                    "delete" => 3,
                    "pageup" => 5,
                    _ => 6,
                };
                if xterm_mod == 1 {
                    Some(format!("\x1b[{n}~").into_bytes())
                } else {
                    Some(format!("\x1b[{n};{xterm_mod}~").into_bytes())
                }
            }
            "f1" | "f2" | "f3" | "f4" => {
                let code = match k.key.as_str() {
                    "f1" => 'P',
                    "f2" => 'Q',
                    "f3" => 'R',
                    _ => 'S',
                };
                if xterm_mod == 1 {
                    Some(format!("\x1bO{code}").into_bytes())
                } else {
                    Some(format!("\x1b[1;{xterm_mod}{code}").into_bytes())
                }
            }
            "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => {
                let n = match k.key.as_str() {
                    "f5" => 15,
                    "f6" => 17,
                    "f7" => 18,
                    "f8" => 19,
                    "f9" => 20,
                    "f10" => 21,
                    "f11" => 23,
                    _ => 24,
                };
                if xterm_mod == 1 {
                    Some(format!("\x1b[{n}~").into_bytes())
                } else {
                    Some(format!("\x1b[{n};{xterm_mod}~").into_bytes())
                }
            }
            "space" if ctrl => Some(vec![0x00]),
            _ if ctrl && !alt => {
                if let Some(ch) = letter {
                    let b = (ch as u8) - b'a' + 1;
                    Some(vec![b])
                } else {
                    match k.key.as_str() {
                        "[" | "2" => Some(vec![if k.key == "2" { 0x00 } else { 0x1b }]),
                        "\\" => Some(vec![0x1c]),
                        "]" => Some(vec![0x1d]),
                        "6" | "^" => Some(vec![0x1e]),
                        "-" | "_" => Some(vec![0x1f]),
                        _ => None,
                    }
                }
            }
            _ if alt && !ctrl => {
                if let Some(kc) = &k.key_char {
                    let mut v = vec![0x1b];
                    v.extend_from_slice(kc.as_bytes());
                    Some(v)
                } else if k.key.chars().count() == 1 {
                    let mut v = vec![0x1b];
                    v.extend_from_slice(k.key.as_bytes());
                    Some(v)
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(bytes) = seq {
            self.send_bytes(bytes, cx);
        }
    }

    fn point_from_mouse(&self, pos: Point<Pixels>) -> (TermPoint, Side) {
        let m = self.metrics.get();
        let x = (f32::from(pos.x) - f32::from(m.bounds.origin.x) - PAD_X).max(0.0);
        let y = (f32::from(pos.y) - f32::from(m.bounds.origin.y) - PAD_Y).max(0.0);
        let col_f = x / m.cell_w;
        let col = (col_f.floor() as usize).min(m.cols.saturating_sub(1));
        let row = (y / m.cell_h).floor() as i32;
        let side = if (col_f - col as f32) >= 0.5 { Side::Right } else { Side::Left };
        let display_offset = self.session.as_ref().map_or(0, |s| s.term.lock().grid().display_offset() as i32);
        let line = Line(row.clamp(0, m.lines.saturating_sub(1) as i32) - display_offset);
        (TermPoint::new(line, Column(col)), side)
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.stop_propagation();
        if ev.button == MouseButton::Right {
            if !self.copy_selection(cx) {
                self.paste_clipboard(cx);
            }
            return;
        }
        if ev.button != MouseButton::Left {
            return;
        }
        let (pt, side) = self.point_from_mouse(ev.position);
        let sel_type = match ev.click_count {
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        if let Some(sess) = &self.session {
            let mut term = sess.term.lock();
            term.selection = Some(Selection::new(sel_type, pt, side));
        }
        self.selecting = true;
        self.selection_started = Some(pt);
        cx.notify();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        let (pt, side) = self.point_from_mouse(ev.position);
        if let Some(sess) = &self.session {
            let mut term = sess.term.lock();
            if let Some(sel) = term.selection.as_mut() {
                sel.update(pt, side);
            }
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if ev.button != MouseButton::Left || !self.selecting {
            return;
        }
        self.selecting = false;
        let (pt, _) = self.point_from_mouse(ev.position);
        if self.selection_started == Some(pt) && ev.click_count == 1 {
            if let Some(sess) = &self.session {
                let mut term = sess.term.lock();
                if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                    term.selection = None;
                }
            }
        }
        self.selection_started = None;
        cx.notify();
    }

    fn on_scroll_wheel(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let m = self.metrics.get();
        let dy = f32::from(ev.delta.pixel_delta(px(m.cell_h)).y);
        let lines = (dy / m.cell_h).round() as i32;
        let lines = if lines == 0 && dy.abs() > 0.1 {
            if dy > 0.0 { 1 } else { -1 }
        } else {
            lines
        };
        if lines == 0 {
            return;
        }
        let Some(sess) = &self.session else { return };
        let alt_scroll = {
            let term = sess.term.lock();
            term.mode().contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        };
        if alt_scroll {
            let app = sess.term.lock().mode().contains(TermMode::APP_CURSOR);
            let seq = match (lines > 0, app) {
                (true, true) => b"\x1bOA".as_slice(),
                (true, false) => b"\x1b[A".as_slice(),
                (false, true) => b"\x1bOB".as_slice(),
                (false, false) => b"\x1b[B".as_slice(),
            };
            let count = lines.unsigned_abs().min(10);
            let mut buf = Vec::with_capacity(seq.len() * count as usize);
            for _ in 0..count {
                buf.extend_from_slice(seq);
            }
            self.send_bytes(buf, cx);
        } else {
            sess.term.lock().scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }
}

impl EntityInputHandler for TerminalPanel {
    fn text_for_range(
        &mut self,
        _range: std::ops::Range<usize>,
        _adjusted_range: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<std::ops::Range<usize>> {
        (!self.ime_marked.is_empty()).then(|| 0..self.ime_marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.ime_marked.is_empty() {
            self.ime_marked.clear();
            cx.notify();
        }
    }

    fn replace_text_in_range(&mut self, _: Option<std::ops::Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.ime_marked.clear();
        if !text.is_empty() {
            self.send_bytes(text.as_bytes().to_vec(), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        new_text: &str,
        _: Option<std::ops::Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_marked = new_text.to_string();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let m = self.metrics.get();
        let (col, row) = self.session.as_ref().map_or((0, 0), |s| {
            let t = s.term.lock();
            let c = t.renderable_content();
            let r = (c.cursor.point.line.0 + c.display_offset as i32).max(0) as usize;
            (c.cursor.point.column.0, r)
        });
        let x = element_bounds.origin.x + px(PAD_X + (col as f32) * m.cell_w);
        let y = element_bounds.origin.y + px(PAD_Y + (row as f32) * m.cell_h);
        Some(Bounds::new(point(x, y), size(px(m.cell_w), px(m.cell_h))))
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

#[derive(Clone, Copy)]
struct TermPalette {
    bg: Hsla,
    fg: Hsla,
    cursor: Hsla,
    selection: Hsla,
    ansi: [Rgb; 16],
}

fn term_palette(dark: bool, p: &Palette) -> TermPalette {
    if dark {
        TermPalette {
            bg: rgb(0x111216).into(),
            fg: rgb(0xE6E9EF).into(),
            cursor: p.accent,
            selection: hsla(212. / 360., 0.70, 0.55, 0.34),
            ansi: [
                Rgb { r: 0x1E, g: 0x1F, b: 0x26 }, // black
                Rgb { r: 0xF3, g: 0x6C, b: 0x76 }, // red
                Rgb { r: 0x63, g: 0xD0, b: 0x8A }, // green
                Rgb { r: 0xEE, g: 0xBE, b: 0x67 }, // yellow
                Rgb { r: 0x6C, g: 0xA8, b: 0xFF }, // blue
                Rgb { r: 0xC8, g: 0x8C, b: 0xF6 }, // magenta
                Rgb { r: 0x5A, g: 0xD1, b: 0xD4 }, // cyan
                Rgb { r: 0xD5, g: 0xD9, b: 0xE2 }, // white
                Rgb { r: 0x6B, g: 0x72, b: 0x80 }, // bright black
                Rgb { r: 0xFF, g: 0x8B, b: 0x94 }, // bright red
                Rgb { r: 0x84, g: 0xE5, b: 0xA6 }, // bright green
                Rgb { r: 0xF9, g: 0xD6, b: 0x82 }, // bright yellow
                Rgb { r: 0x92, g: 0xC2, b: 0xFF }, // bright blue
                Rgb { r: 0xDE, g: 0xAD, b: 0xFF }, // bright magenta
                Rgb { r: 0x82, g: 0xE7, b: 0xEA }, // bright cyan
                Rgb { r: 0xFF, g: 0xFF, b: 0xFF }, // bright white
            ],
        }
    } else {
        TermPalette {
            bg: rgb(0xFAFAFC).into(),
            fg: rgb(0x1E2026).into(),
            cursor: p.accent,
            selection: hsla(212. / 360., 0.75, 0.50, 0.22),
            ansi: [
                Rgb { r: 0x24, g: 0x29, b: 0x2F }, // black
                Rgb { r: 0xCF, g: 0x22, b: 0x2E }, // red
                Rgb { r: 0x1A, g: 0x7F, b: 0x37 }, // green
                Rgb { r: 0x9A, g: 0x67, b: 0x00 }, // yellow
                Rgb { r: 0x09, g: 0x69, b: 0xDA }, // blue
                Rgb { r: 0x82, g: 0x50, b: 0xDF }, // magenta
                Rgb { r: 0x0B, g: 0x7E, b: 0x88 }, // cyan
                Rgb { r: 0x6E, g: 0x77, b: 0x81 }, // white
                Rgb { r: 0x57, g: 0x60, b: 0x6A }, // bright black
                Rgb { r: 0xA4, g: 0x0E, b: 0x26 }, // bright red
                Rgb { r: 0x11, g: 0x63, b: 0x29 }, // bright green
                Rgb { r: 0x7D, g: 0x4E, b: 0x00 }, // bright yellow
                Rgb { r: 0x05, g: 0x50, b: 0xAE }, // bright blue
                Rgb { r: 0x66, g: 0x39, b: 0xBA }, // bright magenta
                Rgb { r: 0x08, g: 0x62, b: 0x6B }, // bright cyan
                Rgb { r: 0x1F, g: 0x23, b: 0x28 }, // bright white
            ],
        }
    }
}

fn hsla_from_rgb(c: Rgb) -> Hsla {
    let val = (u32::from(c.r) << 16) | (u32::from(c.g) << 8) | u32::from(c.b);
    rgb(val).into()
}

fn indexed_rgb(idx: u8, pal: &TermPalette, colors: &alacritty_terminal::term::color::Colors) -> Rgb {
    if let Some(c) = colors[idx as usize] {
        return c;
    }
    match idx {
        0..=15 => pal.ansi[idx as usize],
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let v = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
            Rgb { r: v(r), g: v(g), b: v(b) }
        }
        232..=255 => {
            let g = 8 + (idx - 232) * 10;
            Rgb { r: g, g, b: g }
        }
    }
}

fn resolve_color(
    c: Color,
    is_fg: bool,
    pal: &TermPalette,
    colors: &alacritty_terminal::term::color::Colors,
) -> Hsla {
    match c {
        Color::Spec(r) => hsla_from_rgb(r),
        Color::Indexed(i) => hsla_from_rgb(indexed_rgb(i, pal, colors)),
        Color::Named(named) => {
            if let Some(r) = colors[named] {
                return hsla_from_rgb(r);
            }
            match named {
                NamedColor::Foreground | NamedColor::BrightForeground => pal.fg,
                NamedColor::Background => pal.bg,
                NamedColor::Cursor => pal.cursor,
                NamedColor::Black => hsla_from_rgb(pal.ansi[0]),
                NamedColor::Red => hsla_from_rgb(pal.ansi[1]),
                NamedColor::Green => hsla_from_rgb(pal.ansi[2]),
                NamedColor::Yellow => hsla_from_rgb(pal.ansi[3]),
                NamedColor::Blue => hsla_from_rgb(pal.ansi[4]),
                NamedColor::Magenta => hsla_from_rgb(pal.ansi[5]),
                NamedColor::Cyan => hsla_from_rgb(pal.ansi[6]),
                NamedColor::White => hsla_from_rgb(pal.ansi[7]),
                NamedColor::BrightBlack => hsla_from_rgb(pal.ansi[8]),
                NamedColor::BrightRed => hsla_from_rgb(pal.ansi[9]),
                NamedColor::BrightGreen => hsla_from_rgb(pal.ansi[10]),
                NamedColor::BrightYellow => hsla_from_rgb(pal.ansi[11]),
                NamedColor::BrightBlue => hsla_from_rgb(pal.ansi[12]),
                NamedColor::BrightMagenta => hsla_from_rgb(pal.ansi[13]),
                NamedColor::BrightCyan => hsla_from_rgb(pal.ansi[14]),
                NamedColor::BrightWhite => hsla_from_rgb(pal.ansi[15]),
                NamedColor::DimBlack => hsla_from_rgb(pal.ansi[0]).opacity(0.65),
                NamedColor::DimRed => hsla_from_rgb(pal.ansi[1]).opacity(0.65),
                NamedColor::DimGreen => hsla_from_rgb(pal.ansi[2]).opacity(0.65),
                NamedColor::DimYellow => hsla_from_rgb(pal.ansi[3]).opacity(0.65),
                NamedColor::DimBlue => hsla_from_rgb(pal.ansi[4]).opacity(0.65),
                NamedColor::DimMagenta => hsla_from_rgb(pal.ansi[5]).opacity(0.65),
                NamedColor::DimCyan => hsla_from_rgb(pal.ansi[6]).opacity(0.65),
                NamedColor::DimWhite => hsla_from_rgb(pal.ansi[7]).opacity(0.65),
                _ => if is_fg { pal.fg } else { pal.bg },
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct CellStyle {
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
}

struct RenderedCell {
    col: usize,
    c: char,
    fg: Hsla,
    bg: Option<Hsla>,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    selected: bool,
}

fn header_button(
    id: impl Into<ElementId>,
    icon_name: L,
    tip: &'static str,
    p: Palette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .w(px(24.))
        .h(px(22.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(p.text_secondary)
        .hover(move |s| s.bg(p.hover).text_color(p.text))
        .active(move |s| s.bg(p.pressed))
        .tooltip(move |w, cx| Tooltip::new(crate::i18n::t(tip)).build(w, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(Icon::new(icon_name).size(px(13.)))
}

fn display_title(raw: Option<&str>) -> String {
    let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "PowerShell".into();
    };
    let lower = t.to_ascii_lowercase();
    if lower.ends_with("\\pwsh.exe") || lower == "pwsh.exe" || lower == "pwsh" {
        return "PowerShell 7".into();
    }
    if lower.ends_with("\\powershell.exe") || lower == "powershell.exe" {
        return "PowerShell".into();
    }
    if lower.ends_with(".exe") && (t.contains('\\') || t.contains('/')) {
        if let Some(stem) = Path::new(t).file_stem().and_then(|s| s.to_str()) {
            return stem.to_string();
        }
    }
    t.to_string()
}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.window_id != window.window_handle().window_id() {
            self.window_id = window.window_handle().window_id();
            register_panel(self.window_id, cx.entity().downgrade(), cx);
        }

        let p = Palette::for_window(window);
        let tpal = term_palette(p.dark, &p);
        let focused = self.focus.is_focused(window);

        let title: SharedString = display_title(self.session.as_ref().and_then(|s| s.title.as_deref())).into();
        let cwd_label: SharedString = self.dir.to_string_lossy().into_owned().into();

        let eid = cx.entity_id().as_u64();
        let header = h_flex()
            .h(px(HEADER_HEIGHT))
            .w_full()
            .px_2p5()
            .gap_2()
            .items_center()
            .bg(if p.dark { p.card_bg.opacity(0.65) } else { p.tile_bg })
            .border_b_1()
            .border_color(p.divider)
            .child(Icon::new(L::SquareTerminal).size(px(14.)).text_color(if focused { p.accent } else { p.text_secondary }))
            .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(title))
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(p.text_tertiary).child(cwd_label))
            .child(
                h_flex()
                    .gap_0p5()
                    .items_center()
                    .child(header_button(
                        ("term-sync-dir", eid),
                        L::FolderOpen,
                        "Etkin klasöre git",
                        p,
                        cx.listener(|_, _, _, cx| cx.emit(TerminalEvent::SyncDir)),
                    ))
                    .child(header_button(
                        ("term-restart", eid),
                        L::RotateCw,
                        "Terminali yeniden başlat",
                        p,
                        cx.listener(|this, _, window, cx| {
                            let dir = this.dir.clone();
                            this.start_session(dir, window, cx);
                            window.focus(&this.focus, cx);
                        }),
                    ))
                    .child(header_button(
                        ("term-close", eid),
                        L::X,
                        "Terminali kapat (Ctrl+J)",
                        p,
                        cx.listener(|_, _, _, cx| cx.emit(TerminalEvent::Closed)),
                    )),
            );

        let entity = cx.entity();
        let focus = self.focus.clone();
        let metrics_cell = self.metrics.clone();
        let session_term = self.session.as_ref().map(|s| s.term.clone());
        let session_term_paint = session_term.clone();
        let session_sender = self.session.as_ref().map(|s| s.sender.clone());
        let error_msg = self.error.clone();

        let body: AnyElement = if let Some(err) = error_msg {
            v_flex()
                .flex_1()
                .size_full()
                .bg(tpal.bg)
                .items_center()
                .justify_center()
                .gap_1()
                .child(div().text_sm().text_color(p.danger).child(crate::i18n::t("PowerShell başlatılamadı")))
                .child(div().text_xs().text_color(p.text_secondary).child(err))
                .into_any_element()
        } else {
            let starting = session_term.is_none();
            div()
                .size_full()
                .relative()
                .child(
                    canvas(
                move |bounds, window, _| {
                    let base_font = font(FONT_FAMILY);
                    let measure_run = TextRun {
                        len: 1,
                        font: base_font,
                        color: Hsla::default(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let font_size = px(FONT_SIZE_PX);
                    let shaped = window.text_system().shape_line("M".into(), font_size, &[measure_run], None);
                    let cell_w = f32::from(shaped.width()).max(6.0);
                    let cell_h = (FONT_SIZE_PX * 1.38).round().max(14.0);
                    let usable_w = (f32::from(bounds.size.width) - PAD_X * 2.0).max(cell_w * 2.0);
                    let usable_h = (f32::from(bounds.size.height) - PAD_Y * 2.0).max(cell_h);
                    let cols = (usable_w / cell_w).floor().max(2.0) as usize;
                    let lines = (usable_h / cell_h).floor().max(1.0) as usize;
                    metrics_cell.set(SharedGridMetrics { bounds, cell_w, cell_h, cols, lines });

                    if let Some(term_arc) = &session_term {
                        let mut term = term_arc.lock();
                        if term.columns() != cols || term.screen_lines() != lines {
                            term.resize(TermSize { cols, lines });
                            if let Some(sender) = &session_sender {
                                let _ = sender.send(Msg::Resize(WindowSize {
                                    num_lines: lines as u16,
                                    num_cols: cols as u16,
                                    cell_width: cell_w.round() as u16,
                                    cell_height: cell_h.round() as u16,
                                }));
                            }
                        }
                    }
                    (bounds, cell_w, cell_h, cols, lines)
                },
                move |bounds, (_, cell_w, cell_h, cols, lines), window, cx| {
                    window.handle_input(&focus, ElementInputHandler::new(bounds, entity.clone()), cx);
                    window.paint_quad(fill(bounds, tpal.bg));

                    let Some(term_arc) = &session_term_paint else { return };
                    let mut rows: Vec<Vec<RenderedCell>> = (0..lines).map(|_| Vec::new()).collect();
                    let (cursor_point, cursor_shape, term_focused, display_offset) = {
                        let mut term = term_arc.lock();
                        term.is_focused = focus.is_focused(window);
                        let is_focused = term.is_focused;
                        let content = term.renderable_content();
                        let display_offset = content.display_offset;
                        let cursor = content.cursor;
                        let selection = content.selection;
                        let colors = content.colors;

                        for indexed in content.display_iter {
                            let r = indexed.point.line.0 + display_offset as i32;
                            if r < 0 || (r as usize) >= lines {
                                continue;
                            }
                            let row_idx = r as usize;
                            let cell = indexed.cell;
                            if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                                continue;
                            }

                            let mut fg = resolve_color(cell.fg, true, &tpal, colors);
                            let mut bg = resolve_color(cell.bg, false, &tpal, colors);
                            if cell.flags.contains(Flags::INVERSE) {
                                std::mem::swap(&mut fg, &mut bg);
                            }
                            if cell.flags.contains(Flags::DIM) {
                                fg = fg.opacity(0.65);
                            }
                            if cell.flags.contains(Flags::HIDDEN) {
                                fg = bg;
                            }

                            let selected = selection
                                .as_ref()
                                .is_some_and(|s| s.contains_cell(&indexed, cursor.point, cursor.shape));

                            let has_bg = cell.flags.contains(Flags::INVERSE)
                                || !matches!(cell.bg, Color::Named(NamedColor::Background));

                            rows[row_idx].push(RenderedCell {
                                col: indexed.point.column.0,
                                c: if cell.c == '\0' { ' ' } else { cell.c },
                                fg,
                                bg: has_bg.then_some(bg),
                                bold: cell.flags.contains(Flags::BOLD),
                                italic: cell.flags.contains(Flags::ITALIC),
                                underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
                                strikeout: cell.flags.contains(Flags::STRIKEOUT),
                                selected,
                            });
                        }
                        (cursor.point, cursor.shape, is_focused, display_offset)
                    };

                    let origin_x = f32::from(bounds.origin.x) + PAD_X;
                    let origin_y = f32::from(bounds.origin.y) + PAD_Y;

                    // Pass 1: Cell backgrounds and selection highlights
                    for (r, row) in rows.iter().enumerate() {
                        let y = origin_y + (r as f32) * cell_h;
                        let mut span: Option<(usize, usize, Hsla)> = None;
                        for cell in row {
                            let bg = if cell.selected { Some(tpal.selection) } else { cell.bg };
                            match (span, bg) {
                                (Some((s_col, e_col, s_color)), Some(c)) if e_col + 1 == cell.col && s_color == c => {
                                    span = Some((s_col, cell.col, s_color));
                                }
                                (Some((s_col, e_col, s_color)), other) => {
                                    let x = origin_x + (s_col as f32) * cell_w;
                                    let w = ((e_col - s_col + 1) as f32) * cell_w;
                                    window.paint_quad(fill(Bounds::new(point(px(x), px(y)), size(px(w), px(cell_h))), s_color));
                                    span = other.map(|c| (cell.col, cell.col, c));
                                }
                                (None, Some(c)) => span = Some((cell.col, cell.col, c)),
                                (None, None) => {}
                            }
                        }
                        if let Some((s_col, e_col, s_color)) = span {
                            let x = origin_x + (s_col as f32) * cell_w;
                            let w = ((e_col - s_col + 1) as f32) * cell_w;
                            window.paint_quad(fill(Bounds::new(point(px(x), px(y)), size(px(w), px(cell_h))), s_color));
                        }
                    }

                    // Pass 2: Text runs
                    let font_size = px(FONT_SIZE_PX);
                    let line_height = px(cell_h);
                    for (r, row) in rows.iter().enumerate() {
                        // Trim trailing plain spaces with no underline/strikeout
                        let end = row
                            .iter()
                            .rposition(|c| c.c != ' ' || c.underline || c.strikeout)
                            .map_or(0, |i| i + 1);
                        if end == 0 {
                            continue;
                        }
                        let row_slice = &row[..end];
                        let mut text = String::with_capacity(end);
                        let mut runs: Vec<TextRun> = Vec::new();
                        let mut cur_style: Option<CellStyle> = None;
                        let mut cur_len = 0usize;
                        let mut expected_col = 0usize;

                        for cell in row_slice {
                            while expected_col < cell.col {
                                // Fill any skipped columns (e.g., wide-char spacers shouldn't trigger this,
                                // since wide char advances column by 1 in display, wait: skip spacer pushes column by 1).
                                text.push(' ');
                                let sp_style = CellStyle {
                                    fg: tpal.fg,
                                    bold: false,
                                    italic: false,
                                    underline: false,
                                    strikeout: false,
                                };
                                match cur_style {
                                    Some(s) if s == sp_style => cur_len += 1,
                                    Some(s) => {
                                        runs.push(make_text_run(cur_len, s));
                                        cur_style = Some(sp_style);
                                        cur_len = 1;
                                    }
                                    None => {
                                        cur_style = Some(sp_style);
                                        cur_len = 1;
                                    }
                                }
                                expected_col += 1;
                            }
                            let mut ch_buf = [0u8; 4];
                            let ch_bytes = cell.c.encode_utf8(&mut ch_buf).len();
                            text.push(cell.c);
                            let st = CellStyle {
                                fg: cell.fg,
                                bold: cell.bold,
                                italic: cell.italic,
                                underline: cell.underline,
                                strikeout: cell.strikeout,
                            };
                            match cur_style {
                                Some(s) if s == st => cur_len += ch_bytes,
                                Some(s) => {
                                    runs.push(make_text_run(cur_len, s));
                                    cur_style = Some(st);
                                    cur_len = ch_bytes;
                                }
                                None => {
                                    cur_style = Some(st);
                                    cur_len = ch_bytes;
                                }
                            }
                            expected_col = cell.col + 1;
                        }
                        if let Some(s) = cur_style.filter(|_| cur_len > 0) {
                            runs.push(make_text_run(cur_len, s));
                        }
                        if !text.is_empty() && !runs.is_empty() {
                            let shaped = window.text_system().shape_line(text.into(), font_size, &runs, None);
                            let y = origin_y + (r as f32) * cell_h;
                            let _ = shaped.paint(point(px(origin_x), px(y)), line_height, TextAlign::Left, None, window, cx);
                        }
                    }

                    // Pass 3: Cursor
                    let cur_row = cursor_point.line.0 + display_offset as i32;
                    if cur_row >= 0 && (cur_row as usize) < lines && cursor_point.column.0 < cols && cursor_shape != CursorShape::Hidden {
                        let x = origin_x + (cursor_point.column.0 as f32) * cell_w;
                        let y = origin_y + (cur_row as f32) * cell_h;
                        let cursor_bounds = Bounds::new(point(px(x), px(y)), size(px(cell_w), px(cell_h)));
                        if !term_focused {
                            window.paint_quad(outline(cursor_bounds, tpal.cursor.opacity(0.6), BorderStyle::Solid));
                        } else {
                            match cursor_shape {
                                CursorShape::Beam => {
                                    window.paint_quad(fill(
                                        Bounds::new(point(px(x), px(y + 1.0)), size(px(2.0), px((cell_h - 2.0).max(2.0)))),
                                        tpal.cursor,
                                    ));
                                }
                                CursorShape::Underline => {
                                    window.paint_quad(fill(
                                        Bounds::new(point(px(x), px(y + cell_h - 2.0)), size(px(cell_w), px(2.0))),
                                        tpal.cursor,
                                    ));
                                }
                                CursorShape::HollowBlock => {
                                    window.paint_quad(outline(cursor_bounds, tpal.cursor, BorderStyle::Solid));
                                }
                                CursorShape::Block => {
                                    window.paint_quad(fill(cursor_bounds, tpal.cursor.opacity(0.45)));
                                }
                                CursorShape::Hidden => {}
                            }
                        }
                    }
                },
            )
            .size_full(),
                )
                .when(starting, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top(px(PAD_Y))
                            .left(px(PAD_X))
                            .text_xs()
                            .font_family(FONT_FAMILY)
                            .text_color(p.text_secondary)
                            .child(crate::i18n::t("PowerShell başlatılıyor…")),
                    )
                })
            .into_any_element()
        };

        v_flex()
            .id(("terminal-panel", eid))
            .key_context("TerminalPanel")
            .track_focus(&self.focus)
            .size_full()
            .bg(tpal.bg)
            .child(header)
            .child(
                div()
                    .id(("terminal-viewport", eid))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .cursor_text()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_scroll(cx.listener(Self::on_scroll_wheel))
                    .child(body),
            )
    }
}

fn make_text_run(len: usize, st: CellStyle) -> TextRun {
    let mut f = font(FONT_FAMILY);
    if st.bold {
        f.weight = FontWeight::BOLD;
    }
    if st.italic {
        f.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font: f,
        color: st.fg,
        background_color: None,
        underline: st.underline.then_some(UnderlineStyle { thickness: px(1.), color: Some(st.fg), wavy: false }),
        strikethrough: st.strikeout.then_some(StrikethroughStyle { thickness: px(1.), color: Some(st.fg) }),
    }
}
