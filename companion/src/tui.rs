//! Interactive Vim-compatible Terminal UI (TUI) designed to run directly inside Zed's left/right sidebar Terminal dock.
//! Features:
//! - Full Vim navigation: h/j/k/l, gg/G, H/L (prev/next problem), Ctrl+d/Ctrl+u, za/zM/zR
//! - Modal Vim inline I/O editor (NORMAL / INSERT / COMMAND, `jj` -> NORMAL, :w/:wq/:q, ZZ/ZQ, dd, w/b, 0/$, o/O, Ctrl+S)
//! - Single-key CPH actions: r (run all), R/1-9 (run TC), n (new TC), i/e (edit in/out), x (del TC), s (submit), o (OJ), p (picker)
//! - Zero extra crates, SGR mouse clicks, live sync with Competitive Companion & cph-submit.

use crate::model::{now_ms, PendingSubmit, TestCase, Verdict};
use crate::runner;
use crate::storage::{delete_stored_problem, save_settings, update_tests};
use crate::AppState;
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
enum HitAction {
    RunAll,
    NewTest,
    Submit,
    ToggleOj,
    OpenPicker,
    OpenZed,
    OpenWeb,
    OpenHelp,
    RunOne(usize),
    DeleteTest(usize),
    ToggleCollapse(usize),
    EditInput(usize),
    EditExpected(usize),
    SelectTc(usize),
}

struct HitBox {
    row: usize, // 1-indexed screen row
    x1: usize,  // 1-indexed inclusive
    x2: usize,  // 1-indexed inclusive
    action: HitAction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditField {
    Input,
    Expected,
}

#[derive(Clone, PartialEq, Eq)]
enum VimMode {
    Normal,
    Insert,
    Command(String),
}

enum Mode {
    Main,
    Edit {
        tc_idx: usize,
        field: EditField,
        lines: Vec<String>,
        row: usize,
        col: usize,
        scroll_y: usize,
        vim: VimMode,
        pending: Option<char>,
        last_j_at: Option<Instant>,
        msg: String,
    },
    Picker {
        query: String,
        cursor: usize,
        scroll_y: usize,
        filtering: bool,
    },
    Help,
    ConfirmDeleteProblem,
}

struct TermGuard {
    orig_stty: String,
}

impl TermGuard {
    fn enter() -> Result<Self, String> {
        let orig = Command::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
            .map_err(|e| format!("stty failed: {e}"))?;
        let orig_stty = String::from_utf8_lossy(&orig.stdout).trim().to_string();

        let status = Command::new("stty")
            .args(["-echo", "-icanon", "-ixon", "-isig", "min", "0", "time", "1"])
            .stdin(Stdio::inherit())
            .status()
            .map_err(|e| format!("Failed to enter raw mode: {e}"))?;
        if !status.success() {
            return Err("Could not switch terminal to raw mode (is stdin a TTY?)".to_string());
        }

        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[2J");
        let _ = out.flush();

        Ok(Self { orig_stty })
    }
}

impl Drop for TermGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[0m\x1b[?1049l");
        let _ = out.flush();
        if !self.orig_stty.is_empty() {
            let _ = Command::new("stty")
                .arg(&self.orig_stty)
                .stdin(Stdio::inherit())
                .status();
        }
    }
}

fn term_size() -> (usize, usize) {
    if let Ok(out) = Command::new("stty")
        .arg("size")
        .stdin(Stdio::inherit())
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            let mut it = s.split_whitespace();
            if let (Some(r), Some(c)) = (
                it.next().and_then(|v| v.parse::<usize>().ok()),
                it.next().and_then(|v| v.parse::<usize>().ok()),
            ) {
                return (c.max(24), r.max(10));
            }
        }
    }
    (44, 28)
}

#[derive(Debug)]
enum KeyEvent {
    Char(char),
    Ctrl(char),
    Enter,
    Backspace,
    Delete,
    Esc,
    Tab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    MouseDown { col: usize, row: usize },
    WheelUp,
    WheelDown,
}

fn decode_events(buf: &[u8]) -> Vec<KeyEvent> {
    let mut events = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let b = buf[i];
        if b == 0x1b {
            if i + 1 >= buf.len() {
                events.push(KeyEvent::Esc);
                break;
            }
            if buf[i + 1] == b'[' {
                // SGR mouse: ESC [ < btn ; col ; row (M|m)
                if i + 2 < buf.len() && buf[i + 2] == b'<' {
                    let start = i + 3;
                    let mut end = start;
                    while end < buf.len() && buf[end] != b'M' && buf[end] != b'm' {
                        end += 1;
                    }
                    if end < buf.len() {
                        let is_press = buf[end] == b'M';
                        if is_press {
                            let seq = String::from_utf8_lossy(&buf[start..end]);
                            let parts: Vec<&str> = seq.split(';').collect();
                            if parts.len() == 3 {
                                let btn = parts[0].parse::<u32>().unwrap_or(99);
                                let col = parts[1].parse::<usize>().unwrap_or(1);
                                let row = parts[2].parse::<usize>().unwrap_or(1);
                                match btn {
                                    0 => events.push(KeyEvent::MouseDown { col, row }),
                                    64 => events.push(KeyEvent::WheelUp),
                                    65 => events.push(KeyEvent::WheelDown),
                                    _ => {}
                                }
                            }
                        }
                        i = end + 1;
                        continue;
                    }
                }
                if i + 2 < buf.len() {
                    match buf[i + 2] {
                        b'A' => {
                            events.push(KeyEvent::Up);
                            i += 3;
                            continue;
                        }
                        b'B' => {
                            events.push(KeyEvent::Down);
                            i += 3;
                            continue;
                        }
                        b'C' => {
                            events.push(KeyEvent::Right);
                            i += 3;
                            continue;
                        }
                        b'D' => {
                            events.push(KeyEvent::Left);
                            i += 3;
                            continue;
                        }
                        b'H' => {
                            events.push(KeyEvent::Home);
                            i += 3;
                            continue;
                        }
                        b'F' => {
                            events.push(KeyEvent::End);
                            i += 3;
                            continue;
                        }
                        b'3' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::Delete);
                            i += 4;
                            continue;
                        }
                        b'1' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::Home);
                            i += 4;
                            continue;
                        }
                        b'4' if i + 3 < buf.len() && buf[i + 3] == b'~' => {
                            events.push(KeyEvent::End);
                            i += 4;
                            continue;
                        }
                        _ => {
                            let mut j = i + 2;
                            while j < buf.len() && !(0x40..=0x7e).contains(&buf[j]) {
                                j += 1;
                            }
                            i = (j + 1).min(buf.len());
                            continue;
                        }
                    }
                }
            }
            events.push(KeyEvent::Esc);
            i += 1;
            continue;
        }

        match b {
            b'\r' | b'\n' => events.push(KeyEvent::Enter),
            b'\t' => events.push(KeyEvent::Tab),
            0x7f | 0x08 => events.push(KeyEvent::Backspace),
            0x03 => events.push(KeyEvent::Ctrl('c')),
            0x04 => events.push(KeyEvent::Ctrl('d')),
            0x0b => events.push(KeyEvent::Ctrl('k')),
            0x0e => events.push(KeyEvent::Ctrl('n')),
            0x10 => events.push(KeyEvent::Ctrl('p')),
            0x11 => events.push(KeyEvent::Ctrl('q')),
            0x13 => events.push(KeyEvent::Ctrl('s')),
            0x15 => events.push(KeyEvent::Ctrl('u')),
            0x20..=0x7e => events.push(KeyEvent::Char(b as char)),
            _ => {
                if let Ok(s) = std::str::from_utf8(&buf[i..]) {
                    if let Some(ch) = s.chars().next() {
                        events.push(KeyEvent::Char(ch));
                        i += ch.len_utf8();
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    events
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn pad_visible(text: &str, visible_len: usize, width: usize) -> String {
    if visible_len >= width {
        return String::new();
    }
    format!("{text}{}", " ".repeat(width - visible_len))
}

fn byte_index_at_char(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn next_word_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    if col >= n {
        return n;
    }
    let mut i = col;
    while i < n && !chars[i].is_whitespace() {
        i += 1;
    }
    while i < n && chars[i].is_whitespace() {
        i += 1;
    }
    i.min(n.saturating_sub(1))
}

fn prev_word_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() || col == 0 {
        return 0;
    }
    let mut i = col.min(chars.len() - 1);
    if i > 0 {
        i -= 1;
    }
    while i > 0 && chars[i].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    i
}

struct TuiApp {
    state: Arc<Mutex<AppState>>,
    current_id: Option<String>,
    selected_tc: usize,
    scroll_y: usize,
    follow_selection: bool,
    collapsed: HashSet<(String, usize)>,
    mode: Mode,
    main_pending: Option<char>, // 'g', 'z', 'd'
    status: String,
    status_color: &'static str,
    last_version: u64,
    last_focus_seq: u64,
    last_known_ids: HashSet<String>,
    running: bool,
    run_rx: Option<Receiver<(String, bool, crate::model::RunBatchResult)>>,
    hits: Vec<HitBox>,
    cols: usize,
    rows: usize,
    last_resize_check: Instant,
    last_picked_up_id: Option<u64>,
    quit: bool,
}

impl TuiApp {
    fn new(state: Arc<Mutex<AppState>>) -> Self {
        let (current_id, last_version, last_focus_seq, last_known_ids) = {
            let st = state.lock().unwrap();
            let ids: HashSet<String> = st.problems.keys().cloned().collect();
            let id = st
                .latest_problem_id
                .clone()
                .or_else(|| st.summaries().first().map(|p| p.id.clone()));
            (id, st.version, st.focus_seq, ids)
        };
        let (cols, rows) = term_size();
        Self {
            state,
            current_id,
            selected_tc: 0,
            scroll_y: 0,
            follow_selection: true,
            collapsed: HashSet::new(),
            mode: Mode::Main,
            main_pending: None,
            status: "hjkl move · r run · i/e edit · s submit · ? help".to_string(),
            status_color: "\x1b[38;5;245m",
            last_version,
            last_focus_seq,
            last_known_ids,
            running: false,
            run_rx: None,
            hits: Vec::new(),
            cols,
            rows,
            last_resize_check: Instant::now(),
            last_picked_up_id: None,
            quit: false,
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, color: &'static str) {
        self.status = msg.into();
        self.status_color = color;
    }

    fn select_tc(&mut self, idx: usize) {
        self.selected_tc = idx;
        self.follow_selection = true;
    }

    fn step_problem(&mut self, delta: isize) {
        let list: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.summaries().into_iter().map(|s| s.id).collect()
        };
        if list.is_empty() {
            return;
        }
        let cur = self
            .current_id
            .as_ref()
            .and_then(|id| list.iter().position(|x| x == id))
            .unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(list.len() as isize) as usize;
        self.current_id = Some(list[next].clone());
        self.selected_tc = 0;
        self.scroll_y = 0;
        self.follow_selection = true;
        self.open_in_zed();
    }

    fn tick(&mut self) -> bool {
        let mut dirty = false;

        if self.last_resize_check.elapsed() >= Duration::from_millis(450) {
            self.last_resize_check = Instant::now();
            let (c, r) = term_size();
            if c != self.cols || r != self.rows {
                self.cols = c;
                self.rows = r;
                dirty = true;
            }
        }

        // Check background test runner completion
        if let Some(rx) = &self.run_rx {
            if let Ok((prob_id, is_partial, mut batch)) = rx.try_recv() {
                self.running = false;
                self.run_rx = None;
                let mut st = self.state.lock().unwrap();
                if let Some(stored) = st.problems.get(&prob_id) {
                    if is_partial {
                        if let Some(prev) = st.last_runs.get(&prob_id).cloned() {
                            let mut merged = prev.results;
                            for r in batch.results {
                                if let Some(ex) = merged.iter_mut().find(|x| x.index == r.index) {
                                    *ex = r;
                                } else {
                                    merged.push(r);
                                }
                            }
                            merged.retain(|r| r.index < stored.problem.tests.len());
                            merged.sort_by_key(|r| r.index);
                            batch.passed = merged
                                .iter()
                                .filter(|r| r.verdict == Verdict::Ac)
                                .count();
                            batch.total = stored.problem.tests.len();
                            batch.results = merged;
                        }
                    }
                    let msg = if batch.compile_error.is_some() {
                        ("Compilation Error".to_string(), "\x1b[38;5;203m")
                    } else if batch.passed == batch.total && batch.total > 0 {
                        (
                            format!("All passed ({}/{})", batch.passed, batch.total),
                            "\x1b[38;5;114m",
                        )
                    } else {
                        (
                            format!("Result: {}/{} passed", batch.passed, batch.total),
                            "\x1b[38;5;215m",
                        )
                    };
                    st.last_runs.insert(prob_id, batch);
                    st.bump();
                    drop(st);
                    self.set_status(msg.0, msg.1);
                }
                dirty = true;
            }
        }

        // Watch for Competitive Companion / web UI / --focus updates
        let (ver, fseq, latest, cur_ids, picked_submit) = {
            let st = self.state.lock().unwrap();
            let picked = st
                .pending_submit
                .as_ref()
                .filter(|p| p.picked_up)
                .map(|p| (p.queued_at_ms, p.problem_name.clone()));
            (
                st.version,
                st.focus_seq,
                st.latest_problem_id.clone(),
                st.problems.keys().cloned().collect::<HashSet<_>>(),
                picked,
            )
        };

        if ver != self.last_version {
            self.last_version = ver;
            let focus_changed = fseq != self.last_focus_seq;
            self.last_focus_seq = fseq;
            if let Some(lid) = latest {
                let is_new = !self.last_known_ids.contains(&lid);
                if is_new || focus_changed {
                    self.current_id = Some(lid.clone());
                    self.selected_tc = 0;
                    self.scroll_y = 0;
                    self.follow_selection = true;
                    let name = {
                        let st = self.state.lock().unwrap();
                        st.problems
                            .get(&lid)
                            .map(|p| p.problem.name.clone())
                            .unwrap_or_default()
                    };
                    if focus_changed && !is_new {
                        self.set_status(format!("Focused: {name}"), "\x1b[38;5;75m");
                    } else {
                        self.set_status(format!("Received: {name}"), "\x1b[38;5;114m");
                    }
                }
            }
            self.last_known_ids = cur_ids;
            if self
                .current_id
                .as_ref()
                .is_none_or(|id| !self.last_known_ids.contains(id))
            {
                let st = self.state.lock().unwrap();
                self.current_id = st
                    .latest_problem_id
                    .clone()
                    .or_else(|| st.summaries().first().map(|p| p.id.clone()));
            }
            if let Some((qid, name)) = picked_submit {
                if self.last_picked_up_id != Some(qid) {
                    self.last_picked_up_id = Some(qid);
                    self.set_status(format!("Submitted to browser: {name}"), "\x1b[38;5;114m");
                }
            }
            dirty = true;
        }

        dirty
    }

    fn trigger_run(&mut self, index: Option<usize>) {
        if self.running {
            return;
        }
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let (stored, settings) = {
            let st = self.state.lock().unwrap();
            let Some(sp) = st.problems.get(&id).cloned() else {
                return;
            };
            (sp, st.settings.clone())
        };
        let is_partial = index.is_some();
        let indices = index.map(|i| vec![i]);
        let (tx, rx) = mpsc::channel();
        self.run_rx = Some(rx);
        self.running = true;
        self.set_status(
            match index {
                Some(i) => format!("Running TC {}...", i + 1),
                None => "Compiling & running all...".to_string(),
            },
            "\x1b[38;5;75m",
        );

        thread::spawn(move || {
            let batch = runner::run_problem_tests(&stored, &settings, indices);
            let _ = tx.send((id, is_partial, batch));
        });
    }

    fn add_testcase(&mut self) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let Some(sp) = st.problems.get_mut(&id) else {
            return;
        };
        let mut tests = sp.problem.tests.clone();
        tests.push(TestCase {
            id: Some(now_ms()),
            input: String::new(),
            output: String::new(),
        });
        let new_idx = tests.len() - 1;
        match update_tests(sp, tests) {
            Ok(()) => {
                st.bump();
                drop(st);
                self.select_tc(new_idx);
                self.set_status(format!("Added TC {}", new_idx + 1), "\x1b[38;5;114m");
                self.open_editor(new_idx, EditField::Input, VimMode::Insert);
            }
            Err(e) => {
                drop(st);
                self.set_status(e, "\x1b[38;5;203m");
            }
        }
    }

    fn delete_testcase(&mut self, idx: usize) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let Some(sp) = st.problems.get_mut(&id) else {
            return;
        };
        if idx >= sp.problem.tests.len() {
            return;
        }
        let mut tests = sp.problem.tests.clone();
        tests.remove(idx);
        match update_tests(sp, tests) {
            Ok(()) => {
                let remaining = sp.problem.tests.len();
                if let Some(prev) = st.last_runs.get_mut(&id) {
                    prev.results.retain(|r| r.index != idx);
                    for r in &mut prev.results {
                        if r.index > idx {
                            r.index -= 1;
                        }
                    }
                    prev.total = remaining;
                    prev.passed = prev
                        .results
                        .iter()
                        .filter(|r| r.verdict == Verdict::Ac)
                        .count();
                }
                st.bump();
                drop(st);
                if self.selected_tc >= remaining && remaining > 0 {
                    self.selected_tc = remaining - 1;
                }
                self.follow_selection = true;
                self.set_status(format!("Deleted TC {}", idx + 1), "\x1b[38;5;215m");
            }
            Err(e) => {
                drop(st);
                self.set_status(e, "\x1b[38;5;203m");
            }
        }
    }

    fn trigger_submit(&mut self) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let Some(stored) = st.problems.get(&id).cloned() else {
            return;
        };
        let source_code = match std::fs::read_to_string(&stored.solution_file) {
            Ok(s) => s,
            Err(e) => {
                drop(st);
                self.set_status(format!("Read error: {e}"), "\x1b[38;5;203m");
                return;
            }
        };
        let language_id = st
            .settings
            .cf_language_ids
            .get(&stored.language)
            .copied()
            .unwrap_or(89);
        let pending = PendingSubmit {
            problem_id: stored.id.clone(),
            problem_name: stored.problem.name.clone(),
            url: stored.problem.url.clone(),
            submit_url: stored.problem.submit_url(),
            source_code,
            language_id,
            language: stored.language.clone(),
            queued_at_ms: now_ms(),
            picked_up: false,
        };
        st.pending_submit = Some(pending);
        st.bump();
        drop(st);
        self.set_status(
            format!("Queued for cph-submit (langId={language_id})"),
            "\x1b[38;5;75m",
        );
    }

    fn toggle_oj(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.settings.online_judge = !st.settings.online_judge;
        let on = st.settings.online_judge;
        let _ = save_settings(&st.config.dir, &st.settings);
        st.bump();
        drop(st);
        self.set_status(
            format!("ONLINE_JUDGE: {}", if on { "ON" } else { "OFF" }),
            "\x1b[38;5;221m",
        );
    }

    fn open_in_zed(&mut self) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let (file, custom) = {
            let st = self.state.lock().unwrap();
            let Some(sp) = st.problems.get(&id) else {
                return;
            };
            (sp.solution_file.clone(), st.settings.editor_command.clone())
        };
        match crate::launch_in_editor(&file, &custom) {
            Ok(bin) => self.set_status(format!("Opened in {bin}"), "\x1b[38;5;114m"),
            Err(e) => self.set_status(e, "\x1b[38;5;203m"),
        }
    }

    fn open_web_gui(&mut self) {
        let url = {
            let st = self.state.lock().unwrap();
            format!("http://{}:{}", st.config.host, st.config.port)
        };
        thread::spawn(move || crate::open_gui_window(&url));
        self.set_status("Opening web GUI in browser...", "\x1b[38;5;75m");
    }

    fn open_editor(&mut self, tc_idx: usize, field: EditField, initial_vim: VimMode) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let text = {
            let st = self.state.lock().unwrap();
            let Some(sp) = st.problems.get(&id) else {
                return;
            };
            let Some(tc) = sp.problem.tests.get(tc_idx) else {
                return;
            };
            match field {
                EditField::Input => tc.input.clone(),
                EditField::Expected => tc.output.clone(),
            }
        };
        let mut lines: Vec<String> = text
            .replace("\r\n", "\n")
            .split('\n')
            .map(String::from)
            .collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        self.mode = Mode::Edit {
            tc_idx,
            field,
            lines,
            row: 0,
            col: 0,
            scroll_y: 0,
            vim: initial_vim,
            pending: None,
            last_j_at: None,
            msg: "Esc: NORMAL · jj: NORMAL · :wq/Ctrl+S: save".to_string(),
        };
    }

    fn save_edit_text(&mut self, tc_idx: usize, field: EditField, new_text: String) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let Some(sp) = st.problems.get_mut(&id) else {
            return;
        };
        let mut tests = sp.problem.tests.clone();
        if let Some(tc) = tests.get_mut(tc_idx) {
            match field {
                EditField::Input => tc.input = new_text,
                EditField::Expected => tc.output = new_text,
            }
        }
        match update_tests(sp, tests) {
            Ok(()) => {
                st.bump();
                drop(st);
                self.set_status(format!("Saved TC {}", tc_idx + 1), "\x1b[38;5;114m");
            }
            Err(e) => {
                drop(st);
                self.set_status(e, "\x1b[38;5;203m");
            }
        }
    }

    fn delete_current_problem(&mut self) {
        let Some(id) = self.current_id.clone() else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        let Some(sp) = st.problems.remove(&id) else {
            return;
        };
        let base_dir = st.config.dir.clone();
        match delete_stored_problem(&base_dir, &sp) {
            Ok(msg) => {
                st.last_runs.remove(&id);
                let next = st.summaries().first().map(|p| p.id.clone());
                st.latest_problem_id = next.clone();
                st.bump();
                drop(st);
                self.current_id = next;
                self.selected_tc = 0;
                self.scroll_y = 0;
                self.follow_selection = true;
                self.set_status(msg, "\x1b[38;5;215m");
            }
            Err(e) => {
                st.problems.insert(id, sp);
                drop(st);
                self.set_status(e, "\x1b[38;5;203m");
            }
        }
    }

    fn filtered_problems(&self, query: &str) -> Vec<(String, String, usize, usize)> {
        let q = query.trim().to_ascii_lowercase();
        let st = self.state.lock().unwrap();
        st.summaries()
            .into_iter()
            .filter(|s| {
                if q.is_empty() {
                    return true;
                }
                s.name.to_ascii_lowercase().contains(&q)
                    || s.group.to_ascii_lowercase().contains(&q)
                    || s.solution_file.to_ascii_lowercase().contains(&q)
            })
            .map(|s| (s.id, s.name, s.passed, s.test_count))
            .collect()
    }

    fn handle_event(&mut self, ev: KeyEvent) {
        match &self.mode {
            Mode::Main => self.handle_main_event(ev),
            Mode::Edit { .. } => self.handle_edit_event(ev),
            Mode::Picker { .. } => self.handle_picker_event(ev),
            Mode::Help => match ev {
                KeyEvent::Esc | KeyEvent::Char('q') | KeyEvent::Char('?') | KeyEvent::Enter => {
                    self.mode = Mode::Main;
                }
                _ => {}
            },
            Mode::ConfirmDeleteProblem => match ev {
                KeyEvent::Char('y') | KeyEvent::Char('Y') | KeyEvent::Enter => {
                    self.mode = Mode::Main;
                    self.delete_current_problem();
                }
                _ => {
                    self.mode = Mode::Main;
                    self.set_status("Delete cancelled", "\x1b[38;5;245m");
                }
            },
        }
    }

    fn handle_main_event(&mut self, ev: KeyEvent) {
        let test_count = {
            let st = self.state.lock().unwrap();
            self.current_id
                .as_ref()
                .and_then(|id| st.problems.get(id))
                .map(|sp| sp.problem.tests.len())
                .unwrap_or(0)
        };

        // Handle two-key Vim chords first: gg, za, zM, zR, dd, gf
        if let Some(prefix) = self.main_pending.take() {
            match (prefix, &ev) {
                ('g', KeyEvent::Char('g')) => {
                    self.select_tc(0);
                    return;
                }
                ('g', KeyEvent::Char('f')) => {
                    self.open_in_zed();
                    return;
                }
                ('z', KeyEvent::Char('a')) => {
                    if let Some(id) = self.current_id.clone() {
                        let key = (id, self.selected_tc);
                        if !self.collapsed.remove(&key) {
                            self.collapsed.insert(key);
                        }
                        self.follow_selection = true;
                    }
                    return;
                }
                ('z', KeyEvent::Char('M')) => {
                    if let Some(id) = self.current_id.clone() {
                        for i in 0..test_count {
                            self.collapsed.insert((id.clone(), i));
                        }
                        self.scroll_y = 0;
                        self.follow_selection = true;
                        self.set_status("Collapsed all TCs", "\x1b[38;5;245m");
                    }
                    return;
                }
                ('z', KeyEvent::Char('R')) => {
                    if let Some(id) = self.current_id.clone() {
                        for i in 0..test_count {
                            self.collapsed.remove(&(id.clone(), i));
                        }
                        self.follow_selection = true;
                        self.set_status("Expanded all TCs", "\x1b[38;5;245m");
                    }
                    return;
                }
                ('d', KeyEvent::Char('d')) => {
                    if test_count > 0 {
                        self.delete_testcase(self.selected_tc);
                    }
                    return;
                }
                _ => {
                    // Fall through to normal handling
                }
            }
        }

        match ev {
            KeyEvent::Char('q') | KeyEvent::Ctrl('c') | KeyEvent::Ctrl('q') => {
                self.quit = true;
            }
            KeyEvent::Char('?') => self.mode = Mode::Help,

            // Vim navigation: h/j/k/l, gg/G, Ctrl+d/Ctrl+u, H/L
            KeyEvent::Char('j') | KeyEvent::Down => {
                if test_count > 0 && self.selected_tc + 1 < test_count {
                    self.select_tc(self.selected_tc + 1);
                } else {
                    self.follow_selection = false;
                    self.scroll_y = self.scroll_y.saturating_add(2);
                }
            }
            KeyEvent::Char('k') | KeyEvent::Up => {
                if self.selected_tc > 0 {
                    self.select_tc(self.selected_tc - 1);
                } else {
                    self.follow_selection = false;
                    self.scroll_y = self.scroll_y.saturating_sub(2);
                }
            }
            KeyEvent::Char('h') | KeyEvent::Left => {
                if let Some(id) = self.current_id.clone() {
                    if test_count > 0 {
                        let key = (id, self.selected_tc);
                        if self.collapsed.insert(key) {
                            self.follow_selection = true;
                            self.set_status(
                                format!("Collapsed TC {}", self.selected_tc + 1),
                                "\x1b[38;5;245m",
                            );
                        }
                    }
                }
            }
            KeyEvent::Char('l') | KeyEvent::Right => {
                if let Some(id) = self.current_id.clone() {
                    if test_count > 0 {
                        let key = (id, self.selected_tc);
                        if self.collapsed.remove(&key) {
                            self.follow_selection = true;
                            self.set_status(
                                format!("Expanded TC {}", self.selected_tc + 1),
                                "\x1b[38;5;245m",
                            );
                        }
                    }
                }
            }
            KeyEvent::Char('g') => {
                self.main_pending = Some('g');
            }
            KeyEvent::Char('G') => {
                if test_count > 0 {
                    self.select_tc(test_count - 1);
                }
            }
            KeyEvent::Char('z') => {
                self.main_pending = Some('z');
            }
            KeyEvent::Char('d') => {
                self.main_pending = Some('d');
            }
            KeyEvent::Char('H') => self.step_problem(-1),
            KeyEvent::Char('L') => self.step_problem(1),
            KeyEvent::Ctrl('d') => {
                self.follow_selection = false;
                let step = (self.rows / 2).max(4);
                self.scroll_y = self.scroll_y.saturating_add(step);
            }
            KeyEvent::Ctrl('u') => {
                self.follow_selection = false;
                let step = (self.rows / 2).max(4);
                self.scroll_y = self.scroll_y.saturating_sub(step);
            }
            KeyEvent::WheelDown => {
                self.follow_selection = false;
                self.scroll_y = self.scroll_y.saturating_add(3);
            }
            KeyEvent::WheelUp => {
                self.follow_selection = false;
                self.scroll_y = self.scroll_y.saturating_sub(3);
            }
            KeyEvent::Tab => {
                if let Some(id) = self.current_id.clone() {
                    let key = (id, self.selected_tc);
                    if !self.collapsed.remove(&key) {
                        self.collapsed.insert(key);
                    }
                    self.follow_selection = true;
                }
            }

            // CPH Actions
            KeyEvent::Char('r') | KeyEvent::Enter => self.trigger_run(None),
            KeyEvent::Char('R') => {
                if test_count > 0 {
                    self.trigger_run(Some(self.selected_tc));
                }
            }
            KeyEvent::Char('n') | KeyEvent::Char('a') => self.add_testcase(),
            KeyEvent::Char('s') => self.trigger_submit(),
            KeyEvent::Char('o') => self.toggle_oj(),
            KeyEvent::Char('v') | KeyEvent::Char('f') => self.open_in_zed(),
            KeyEvent::Char('w') => self.open_web_gui(),
            KeyEvent::Char('u') => {
                let mut st = self.state.lock().unwrap();
                st.reload_from_disk();
                let count = st.problems.len();
                drop(st);
                self.set_status(format!("Reloaded {count} problems"), "\x1b[38;5;75m");
            }
            KeyEvent::Char('p') | KeyEvent::Char('/') => {
                self.mode = Mode::Picker {
                    query: String::new(),
                    cursor: 0,
                    scroll_y: 0,
                    filtering: true,
                };
            }
            KeyEvent::Char('i') => {
                if test_count > 0 {
                    self.open_editor(self.selected_tc, EditField::Input, VimMode::Insert);
                }
            }
            KeyEvent::Char('I') => {
                if test_count > 0 {
                    self.open_editor(self.selected_tc, EditField::Input, VimMode::Normal);
                }
            }
            KeyEvent::Char('e') => {
                if test_count > 0 {
                    self.open_editor(self.selected_tc, EditField::Expected, VimMode::Insert);
                }
            }
            KeyEvent::Char('E') => {
                if test_count > 0 {
                    self.open_editor(self.selected_tc, EditField::Expected, VimMode::Normal);
                }
            }
            KeyEvent::Char('x') => {
                if test_count > 0 {
                    self.delete_testcase(self.selected_tc);
                }
            }
            KeyEvent::Char('D') => {
                if self.current_id.is_some() {
                    self.mode = Mode::ConfirmDeleteProblem;
                }
            }
            KeyEvent::Char(c) if ('1'..='9').contains(&c) => {
                let idx = (c as u8 - b'1') as usize;
                if idx < test_count {
                    self.select_tc(idx);
                    self.trigger_run(Some(idx));
                }
            }
            KeyEvent::MouseDown { col, row } => {
                let hit = self
                    .hits
                    .iter()
                    .find(|h| h.row == row && col >= h.x1 && col <= h.x2)
                    .map(|h| h.action.clone());
                if let Some(action) = hit {
                    match action {
                        HitAction::RunAll => self.trigger_run(None),
                        HitAction::NewTest => self.add_testcase(),
                        HitAction::Submit => self.trigger_submit(),
                        HitAction::ToggleOj => self.toggle_oj(),
                        HitAction::OpenPicker => {
                            self.mode = Mode::Picker {
                                query: String::new(),
                                cursor: 0,
                                scroll_y: 0,
                                filtering: true,
                            };
                        }
                        HitAction::OpenZed => self.open_in_zed(),
                        HitAction::OpenWeb => self.open_web_gui(),
                        HitAction::OpenHelp => self.mode = Mode::Help,
                        HitAction::RunOne(i) => {
                            self.select_tc(i);
                            self.trigger_run(Some(i));
                        }
                        HitAction::DeleteTest(i) => self.delete_testcase(i),
                        HitAction::ToggleCollapse(i) => {
                            self.select_tc(i);
                            if let Some(id) = self.current_id.clone() {
                                let key = (id, i);
                                if !self.collapsed.remove(&key) {
                                    self.collapsed.insert(key);
                                }
                            }
                        }
                        HitAction::EditInput(i) => {
                            self.select_tc(i);
                            self.open_editor(i, EditField::Input, VimMode::Insert);
                        }
                        HitAction::EditExpected(i) => {
                            self.select_tc(i);
                            self.open_editor(i, EditField::Expected, VimMode::Insert);
                        }
                        HitAction::SelectTc(i) => self.select_tc(i),
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_edit_event(&mut self, ev: KeyEvent) {
        let mut save_and_close: Option<(usize, EditField, String)> = None;
        let mut save_keep_open: Option<(usize, EditField, String)> = None;
        let mut cancel = false;

        if let Mode::Edit {
            tc_idx,
            field,
            lines,
            row,
            col,
            scroll_y,
            vim,
            pending,
            last_j_at,
            msg,
        } = &mut self.mode
        {
            // Mouse click on top bar [Save] / [Esc]
            if let KeyEvent::MouseDown { row: mrow, col: mcol } = ev {
                if mrow == 1 {
                    if mcol >= self.cols.saturating_sub(7) {
                        cancel = true;
                    } else if mcol >= self.cols.saturating_sub(16) {
                        save_and_close = Some((*tc_idx, *field, lines.join("\n")));
                    }
                }
            } else if matches!(ev, KeyEvent::Ctrl('s')) {
                save_and_close = Some((*tc_idx, *field, lines.join("\n")));
            } else {
                match vim.clone() {
                    VimMode::Command(mut cmd) => match ev {
                        KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                            *vim = VimMode::Normal;
                            msg.clear();
                        }
                        KeyEvent::Enter => {
                            let c = cmd.trim().to_string();
                            *vim = VimMode::Normal;
                            match c.as_str() {
                                "w" => {
                                    save_keep_open = Some((*tc_idx, *field, lines.join("\n")));
                                    *msg = "Written".to_string();
                                }
                                "wq" | "x" => {
                                    save_and_close = Some((*tc_idx, *field, lines.join("\n")));
                                }
                                "q" | "q!" => cancel = true,
                                "" => {}
                                other => *msg = format!("Unknown command :{other}"),
                            }
                        }
                        KeyEvent::Backspace => {
                            if cmd.pop().is_none() {
                                *vim = VimMode::Normal;
                            } else {
                                *vim = VimMode::Command(cmd);
                            }
                        }
                        KeyEvent::Char(ch) => {
                            cmd.push(ch);
                            *vim = VimMode::Command(cmd);
                        }
                        _ => {}
                    },
                    VimMode::Insert => match ev {
                        KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                            *vim = VimMode::Normal;
                            *last_j_at = None;
                            if *col > 0 {
                                *col -= 1;
                            }
                            *msg = "NORMAL (hjkl move · i edit · :wq save · q discard)".to_string();
                        }
                        KeyEvent::Char('j') => {
                            let is_jj = last_j_at
                                .is_some_and(|t| t.elapsed() < Duration::from_millis(320));
                            if is_jj {
                                // Remove the first 'j' that was just inserted
                                if *col > 0 {
                                    let cur = &mut lines[*row];
                                    let end = byte_index_at_char(cur, *col);
                                    let start = byte_index_at_char(cur, *col - 1);
                                    cur.replace_range(start..end, "");
                                    *col -= 1;
                                }
                                if *col > 0 {
                                    *col -= 1;
                                }
                                *vim = VimMode::Normal;
                                *last_j_at = None;
                                *msg = "NORMAL (hjkl · :wq save · :q discard)".to_string();
                            } else {
                                let cur = &mut lines[*row];
                                let byte = byte_index_at_char(cur, *col);
                                cur.insert(byte, 'j');
                                *col += 1;
                                *last_j_at = Some(Instant::now());
                            }
                        }
                        other => {
                            *last_j_at = None;
                            match other {
                                KeyEvent::Enter => {
                                    let cur = &mut lines[*row];
                                    let split_byte = byte_index_at_char(cur, *col);
                                    let tail = cur.split_off(split_byte);
                                    *row += 1;
                                    lines.insert(*row, tail);
                                    *col = 0;
                                }
                                KeyEvent::Backspace => {
                                    if *col > 0 {
                                        let cur = &mut lines[*row];
                                        let end = byte_index_at_char(cur, *col);
                                        let start = byte_index_at_char(cur, *col - 1);
                                        cur.replace_range(start..end, "");
                                        *col -= 1;
                                    } else if *row > 0 {
                                        let cur = lines.remove(*row);
                                        *row -= 1;
                                        *col = lines[*row].chars().count();
                                        lines[*row].push_str(&cur);
                                    }
                                }
                                KeyEvent::Delete => {
                                    let cur_len = lines[*row].chars().count();
                                    if *col < cur_len {
                                        let cur = &mut lines[*row];
                                        let start = byte_index_at_char(cur, *col);
                                        let end = byte_index_at_char(cur, *col + 1);
                                        cur.replace_range(start..end, "");
                                    } else if *row + 1 < lines.len() {
                                        let next = lines.remove(*row + 1);
                                        lines[*row].push_str(&next);
                                    }
                                }
                                KeyEvent::Left => {
                                    if *col > 0 {
                                        *col -= 1;
                                    } else if *row > 0 {
                                        *row -= 1;
                                        *col = lines[*row].chars().count();
                                    }
                                }
                                KeyEvent::Right => {
                                    let len = lines[*row].chars().count();
                                    if *col < len {
                                        *col += 1;
                                    } else if *row + 1 < lines.len() {
                                        *row += 1;
                                        *col = 0;
                                    }
                                }
                                KeyEvent::Up => {
                                    if *row > 0 {
                                        *row -= 1;
                                        *col = (*col).min(lines[*row].chars().count());
                                    }
                                }
                                KeyEvent::Down => {
                                    if *row + 1 < lines.len() {
                                        *row += 1;
                                        *col = (*col).min(lines[*row].chars().count());
                                    }
                                }
                                KeyEvent::Home => *col = 0,
                                KeyEvent::End => *col = lines[*row].chars().count(),
                                KeyEvent::Char(c) => {
                                    let cur = &mut lines[*row];
                                    let byte = byte_index_at_char(cur, *col);
                                    cur.insert(byte, c);
                                    *col += 1;
                                }
                                KeyEvent::Tab => {
                                    let cur = &mut lines[*row];
                                    let byte = byte_index_at_char(cur, *col);
                                    cur.insert_str(byte, "  ");
                                    *col += 2;
                                }
                                _ => {}
                            }
                        }
                    },
                    VimMode::Normal => {
                        if let Some(p) = pending.take() {
                            match (p, &ev) {
                                ('g', KeyEvent::Char('g')) => {
                                    *row = 0;
                                    *col = (*col).min(lines[0].chars().count().saturating_sub(1));
                                }
                                ('d', KeyEvent::Char('d')) => {
                                    if lines.len() > 1 {
                                        lines.remove(*row);
                                        if *row >= lines.len() {
                                            *row = lines.len() - 1;
                                        }
                                    } else {
                                        lines[0].clear();
                                    }
                                    *col = (*col).min(lines[*row].chars().count().saturating_sub(1));
                                }
                                ('Z', KeyEvent::Char('Z')) => {
                                    save_and_close = Some((*tc_idx, *field, lines.join("\n")));
                                }
                                ('Z', KeyEvent::Char('Q')) => cancel = true,
                                _ => {}
                            }
                        } else {
                            match ev {
                                KeyEvent::Char('h') | KeyEvent::Left => {
                                    *col = col.saturating_sub(1);
                                }
                                KeyEvent::Char('l') | KeyEvent::Right => {
                                    let max_c = lines[*row].chars().count().saturating_sub(1);
                                    if *col < max_c {
                                        *col += 1;
                                    }
                                }
                                KeyEvent::Char('j') | KeyEvent::Down => {
                                    if *row + 1 < lines.len() {
                                        *row += 1;
                                        let max_c = lines[*row].chars().count().saturating_sub(1);
                                        *col = (*col).min(max_c);
                                    }
                                }
                                KeyEvent::Char('k') | KeyEvent::Up => {
                                    if *row > 0 {
                                        *row -= 1;
                                        let max_c = lines[*row].chars().count().saturating_sub(1);
                                        *col = (*col).min(max_c);
                                    }
                                }
                                KeyEvent::Char('0') | KeyEvent::Char('^') | KeyEvent::Home => {
                                    *col = 0;
                                }
                                KeyEvent::Char('$') | KeyEvent::End => {
                                    *col = lines[*row].chars().count().saturating_sub(1);
                                }
                                KeyEvent::Char('w') => {
                                    *col = next_word_col(&lines[*row], *col);
                                }
                                KeyEvent::Char('b') => {
                                    *col = prev_word_col(&lines[*row], *col);
                                }
                                KeyEvent::Char('g') => *pending = Some('g'),
                                KeyEvent::Char('G') => {
                                    *row = lines.len().saturating_sub(1);
                                    let max_c = lines[*row].chars().count().saturating_sub(1);
                                    *col = (*col).min(max_c);
                                }
                                KeyEvent::Char('d') => *pending = Some('d'),
                                KeyEvent::Char('Z') => *pending = Some('Z'),
                                KeyEvent::Char('x') | KeyEvent::Delete => {
                                    let len = lines[*row].chars().count();
                                    if len > 0 {
                                        let c = (*col).min(len - 1);
                                        let start = byte_index_at_char(&lines[*row], c);
                                        let end = byte_index_at_char(&lines[*row], c + 1);
                                        lines[*row].replace_range(start..end, "");
                                        let new_len = lines[*row].chars().count();
                                        *col = c.min(new_len.saturating_sub(1));
                                    }
                                }
                                KeyEvent::Char('i') => {
                                    *vim = VimMode::Insert;
                                    *msg = "INSERT".to_string();
                                }
                                KeyEvent::Char('a') => {
                                    let len = lines[*row].chars().count();
                                    if *col < len {
                                        *col += 1;
                                    }
                                    *vim = VimMode::Insert;
                                    *msg = "INSERT".to_string();
                                }
                                KeyEvent::Char('I') => {
                                    *col = 0;
                                    *vim = VimMode::Insert;
                                    *msg = "INSERT".to_string();
                                }
                                KeyEvent::Char('A') => {
                                    *col = lines[*row].chars().count();
                                    *vim = VimMode::Insert;
                                    *msg = "INSERT".to_string();
                                }
                                KeyEvent::Char('o') => {
                                    *row += 1;
                                    lines.insert(*row, String::new());
                                    *col = 0;
                                    *vim = VimMode::Insert;
                                    *msg = "INSERT".to_string();
                                }
                                KeyEvent::Char('O') => {
                                    lines.insert(*row, String::new());
                                    *col = 0;
                                    *vim = VimMode::Insert;
                                    *msg = "INSERT".to_string();
                                }
                                KeyEvent::Char(':') => {
                                    *vim = VimMode::Command(String::new());
                                }
                                KeyEvent::Char('q') | KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                                    cancel = true;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }

            let view_h = self.rows.saturating_sub(4).max(3);
            if *row < *scroll_y {
                *scroll_y = *row;
            } else if *row >= *scroll_y + view_h {
                *scroll_y = *row + 1 - view_h;
            }
        }

        if let Some((tc_idx, field, text)) = save_keep_open {
            self.save_edit_text(tc_idx, field, text);
        }
        if cancel {
            self.mode = Mode::Main;
            self.set_status("Edit discarded", "\x1b[38;5;245m");
            return;
        }
        if let Some((tc_idx, field, text)) = save_and_close {
            self.mode = Mode::Main;
            self.save_edit_text(tc_idx, field, text);
        }
    }

    fn handle_picker_event(&mut self, ev: KeyEvent) {
        let query = match &self.mode {
            Mode::Picker { query, .. } => query.clone(),
            _ => return,
        };
        let list = self.filtered_problems(&query);
        let total = list.len();

        let mut pick_id: Option<String> = None;
        let mut close = false;

        if let Mode::Picker {
            query,
            cursor,
            scroll_y,
            filtering,
        } = &mut self.mode
        {
            match ev {
                KeyEvent::Ctrl('c') => close = true,
                KeyEvent::Enter => {
                    if let Some((id, _, _, _)) = list.get(*cursor) {
                        pick_id = Some(id.clone());
                    }
                    close = true;
                }
                KeyEvent::Up | KeyEvent::Ctrl('k') | KeyEvent::Ctrl('p') => {
                    if *cursor > 0 {
                        *cursor -= 1;
                    }
                }
                KeyEvent::Down | KeyEvent::Ctrl('n') => {
                    if *cursor + 1 < total {
                        *cursor += 1;
                    }
                }
                KeyEvent::MouseDown { row, .. } => {
                    if row >= 3 {
                        let idx = *scroll_y + (row - 3);
                        if let Some((id, _, _, _)) = list.get(idx) {
                            pick_id = Some(id.clone());
                            close = true;
                        }
                    }
                }
                other => {
                    if *filtering {
                        match other {
                            KeyEvent::Esc => *filtering = false,
                            KeyEvent::Backspace => {
                                query.pop();
                                *cursor = 0;
                                *scroll_y = 0;
                            }
                            KeyEvent::Char(c) => {
                                query.push(c);
                                *cursor = 0;
                                *scroll_y = 0;
                            }
                            _ => {}
                        }
                    } else {
                        match other {
                            KeyEvent::Esc | KeyEvent::Char('q') => close = true,
                            KeyEvent::Char('j') => {
                                if *cursor + 1 < total {
                                    *cursor += 1;
                                }
                            }
                            KeyEvent::Char('k') => {
                                if *cursor > 0 {
                                    *cursor -= 1;
                                }
                            }
                            KeyEvent::Char('g') => *cursor = 0,
                            KeyEvent::Char('G') => *cursor = total.saturating_sub(1),
                            KeyEvent::Char('/') | KeyEvent::Char('i') => *filtering = true,
                            _ => {}
                        }
                    }
                }
            }
            let view_h = self.rows.saturating_sub(4).max(3);
            if *cursor < *scroll_y {
                *scroll_y = *cursor;
            } else if *cursor >= *scroll_y + view_h {
                *scroll_y = *cursor + 1 - view_h;
            }
        }

        if let Some(id) = pick_id {
            self.current_id = Some(id);
            self.selected_tc = 0;
            self.scroll_y = 0;
            self.follow_selection = true;
            self.open_in_zed();
        }
        if close {
            self.mode = Mode::Main;
        }
    }

    fn render(&mut self) {
        self.hits.clear();
        let mut out = String::with_capacity(8192);
        out.push_str("\x1b[H\x1b[?25l");

        match &self.mode {
            Mode::Main => self.render_main(&mut out),
            Mode::Edit {
                tc_idx,
                field,
                lines,
                row,
                col,
                scroll_y,
                vim,
                msg,
                ..
            } => {
                render_edit(
                    self.cols,
                    self.rows,
                    &mut out,
                    *tc_idx,
                    *field,
                    lines,
                    *row,
                    *col,
                    *scroll_y,
                    vim,
                    msg,
                );
            }
            Mode::Picker {
                query,
                cursor,
                scroll_y,
                filtering,
            } => {
                self.render_picker(&mut out, query.clone(), *cursor, *scroll_y, *filtering);
            }
            Mode::Help => {
                render_help(self.cols, self.rows, &mut out);
            }
            Mode::ConfirmDeleteProblem => {
                self.render_main(&mut out);
                let name = {
                    let st = self.state.lock().unwrap();
                    self.current_id
                        .as_ref()
                        .and_then(|id| st.problems.get(id))
                        .map(|sp| {
                            let kind = if sp.storage_mode() == "cph" {
                                "Remove .prob (keeps source)"
                            } else {
                                "Delete folder"
                            };
                            format!("{kind}: {}?", sp.problem.name)
                        })
                        .unwrap_or_else(|| "Delete problem?".to_string())
                };
                let bar = truncate_str(&format!("{name} [y/N]"), self.cols);
                out.push_str(&format!(
                    "\x1b[{};1H\x1b[48;5;124m\x1b[97;1m{}\x1b[0m",
                    self.rows,
                    pad_visible(&bar, bar.chars().count(), self.cols)
                ));
            }
        }

        let mut stdout = io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }

    fn render_main(&mut self, out: &mut String) {
        let w = self.cols;
        let h = self.rows;
        let mut r = 1usize;

        let (port, cport, oj, pending_picked, sp, last_run, total_problems) = {
            let st = self.state.lock().unwrap();
            let sp = self
                .current_id
                .as_ref()
                .and_then(|id| st.problems.get(id).cloned());
            let lr = self
                .current_id
                .as_ref()
                .and_then(|id| st.last_runs.get(id).cloned());
            let picked = st
                .pending_submit
                .as_ref()
                .map(|p| (p.problem_id.clone(), p.picked_up));
            (
                st.config.port,
                st.config.companion_port,
                st.settings.online_judge,
                picked,
                sp,
                lr,
                st.problems.len(),
            )
        };

        // Row 1: Header bar
        let port_str = if cport != 0 && cport != port {
            format!(":{cport}")
        } else {
            format!(":{port}")
        };
        let title = " CPH Judge";
        let right = format!("● {port_str} ");
        let gap = w.saturating_sub(title.chars().count() + right.chars().count());
        out.push_str(&format!(
            "\x1b[{r};1H\x1b[48;5;235m\x1b[97;1m{title}\x1b[0;48;5;235m{}\x1b[38;5;77m{right}\x1b[0m",
            " ".repeat(gap)
        ));
        r += 1;

        // Problem row
        if let Some(ref sp) = sp {
            let passed = last_run.as_ref().map(|b| b.passed).unwrap_or(0);
            let total = sp.problem.tests.len();
            let badge = format!(" {passed}/{total} ");
            let badge_bg = if last_run.is_none() {
                "\x1b[48;5;239m\x1b[38;5;252m"
            } else if passed == total && total > 0 {
                "\x1b[48;5;28m\x1b[97;1m"
            } else {
                "\x1b[48;5;124m\x1b[97;1m"
            };
            let max_name = w.saturating_sub(badge.chars().count() + 2);
            let name = truncate_str(&sp.problem.name, max_name);
            let pad = w.saturating_sub(name.chars().count() + badge.chars().count() + 1);
            out.push_str(&format!(
                "\x1b[{r};1H\x1b[48;5;234m\x1b[97;1m {name}\x1b[0;48;5;234m{}{badge_bg}{badge}\x1b[0m",
                " ".repeat(pad)
            ));
            r += 1;
        } else {
            let msg = format!(" No problems yet ({total_problems})");
            let t = truncate_str(&msg, w);
            out.push_str(&format!(
                "\x1b[{r};1H\x1b[48;5;234m\x1b[38;5;246m{}\x1b[0m",
                pad_visible(&t, t.chars().count(), w)
            ));
            r += 1;
        }

        // Action buttons (wrap cleanly on narrow sidebars)
        let run_lbl = if self.running { " ... " } else { " r:Run " };
        let oj_lbl = if oj { " o:OJ✓ " } else { " o:OJ " };
        let buttons: Vec<(&str, &str, HitAction)> = vec![
            (run_lbl, "\x1b[48;5;32m\x1b[97;1m", HitAction::RunAll),
            (" n:+TC ", "\x1b[48;5;70m\x1b[97;1m", HitAction::NewTest),
            (" s:Sub ", "\x1b[48;5;31m\x1b[97;1m", HitAction::Submit),
            (
                oj_lbl,
                if oj {
                    "\x1b[48;5;136m\x1b[97;1m"
                } else {
                    "\x1b[48;5;238m\x1b[38;5;250m"
                },
                HitAction::ToggleOj,
            ),
            (" p:List ", "\x1b[48;5;238m\x1b[38;5;252m", HitAction::OpenPicker),
            (" v:Zed ", "\x1b[48;5;238m\x1b[38;5;252m", HitAction::OpenZed),
            (" w:Web ", "\x1b[48;5;238m\x1b[38;5;252m", HitAction::OpenWeb),
            (" ?:Key ", "\x1b[48;5;238m\x1b[38;5;252m", HitAction::OpenHelp),
        ];

        let mut x = 1usize;
        let mut line_buf = String::from("\x1b[48;5;234m");
        let mut any_on_row = false;
        for (lbl, style, act) in buttons {
            let len = lbl.chars().count();
            if any_on_row && x + len > w {
                let rem = w.saturating_sub(x - 1);
                out.push_str(&format!(
                    "\x1b[{r};1H{line_buf}\x1b[48;5;234m{}\x1b[0m",
                    " ".repeat(rem)
                ));
                r += 1;
                x = 1;
                line_buf = String::from("\x1b[48;5;234m");
                any_on_row = false;
            }
            if x + len <= w + 1 {
                self.hits.push(HitBox {
                    row: r,
                    x1: x,
                    x2: x + len - 1,
                    action: act,
                });
                line_buf.push_str(style);
                line_buf.push_str(lbl);
                line_buf.push_str("\x1b[48;5;234m ");
                x += len + 1;
                any_on_row = true;
            }
        }
        if any_on_row {
            let rem = w.saturating_sub(x - 1);
            out.push_str(&format!(
                "\x1b[{r};1H{line_buf}\x1b[48;5;234m{}\x1b[0m",
                " ".repeat(rem)
            ));
            r += 1;
        }

        // Submit pending notice line if active
        if let (Some(ref sp), Some((ref pid, picked))) = (&sp, &pending_picked) {
            if pid == &sp.id && r + 2 < h {
                let (bg, txt) = if *picked {
                    ("\x1b[48;5;22m\x1b[38;5;156m", " ✓ Picked up by cph-submit")
                } else {
                    ("\x1b[48;5;24m\x1b[38;5;153m", " ◷ Queued on :27121/getSubmit")
                };
                let t = truncate_str(txt, w);
                out.push_str(&format!(
                    "\x1b[{r};1H{bg}{}\x1b[0m",
                    pad_visible(&t, t.chars().count(), w)
                ));
                r += 1;
            }
        }

        out.push_str(&format!(
            "\x1b[{r};1H\x1b[38;5;238m{}\x1b[0m",
            "─".repeat(w)
        ));
        r += 1;

        let body_start = r;
        let footer_row = h;
        let hint_row = h.saturating_sub(1);
        let body_height = hint_row.saturating_sub(body_start);

        let mut vlines: Vec<(String, Vec<(usize, usize, HitAction)>)> = Vec::new();
        let mut sel_range: Option<(usize, usize)> = None;

        if let Some(ref sp) = sp {
            if let Some(ref lr) = last_run {
                if let Some(ref ce) = lr.compile_error {
                    vlines.push((
                        format!(
                            "\x1b[48;5;52m\x1b[38;5;210;1m{}\x1b[0m",
                            pad_visible(" Compile Error:", 15, w)
                        ),
                        vec![],
                    ));
                    for line in ce.lines().take(12) {
                        let t = truncate_str(&format!(" {line}"), w);
                        vlines.push((
                            format!(
                                "\x1b[48;5;52m\x1b[38;5;217m{}\x1b[0m",
                                pad_visible(&t, t.chars().count(), w)
                            ),
                            vec![],
                        ));
                    }
                    vlines.push((String::new(), vec![]));
                }
            }

            if sp.problem.tests.is_empty() {
                vlines.push((
                    "\x1b[38;5;245m No testcases. Press 'n' to add one.\x1b[0m".to_string(),
                    vec![],
                ));
            }

            for (i, tc) in sp.problem.tests.iter().enumerate() {
                let start_line = vlines.len();
                let res = last_run
                    .as_ref()
                    .and_then(|lr| lr.results.iter().find(|x| x.index == i));
                let is_sel = i == self.selected_tc;
                let is_collapsed = self.collapsed.contains(&(sp.id.clone(), i));
                let accent = if is_sel {
                    "\x1b[38;5;75m▌\x1b[0m"
                } else {
                    " "
                };
                let chev = if is_collapsed { "▸" } else { "▾" };
                let verdict_str = match res {
                    Some(x) => match x.verdict {
                        Verdict::Ac => {
                            format!(" \x1b[48;5;22m\x1b[38;5;114;1m AC \x1b[0m {}ms", x.time_ms)
                        }
                        Verdict::Wa => {
                            format!(" \x1b[48;5;52m\x1b[38;5;210;1m WA \x1b[0m {}ms", x.time_ms)
                        }
                        Verdict::Tle => {
                            format!(" \x1b[48;5;94m\x1b[38;5;221;1m TLE \x1b[0m {}ms", x.time_ms)
                        }
                        Verdict::Re => {
                            format!(" \x1b[48;5;53m\x1b[38;5;213;1m RE \x1b[0m {}ms", x.time_ms)
                        }
                        Verdict::Ce => " \x1b[48;5;52m\x1b[38;5;210;1m CE \x1b[0m".to_string(),
                        Verdict::Done => {
                            format!(" \x1b[48;5;24m\x1b[38;5;153;1m OK \x1b[0m {}ms", x.time_ms)
                        }
                    },
                    None => String::new(),
                };
                let verdict_vis = match res {
                    Some(x) => match x.verdict {
                        Verdict::Ce => 5,
                        Verdict::Tle => format!(" TLE  {}ms", x.time_ms).chars().count(),
                        _ => format!(" AC  {}ms", x.time_ms).chars().count(),
                    },
                    None => 0,
                };

                let left_text = format!("{chev} TC {}", i + 1);
                let left_vis = 1 + left_text.chars().count() + verdict_vis;
                let btns_vis = 7;
                let pad = w.saturating_sub(left_vis + btns_vis);
                let run_x1 = w.saturating_sub(6);
                let del_x1 = w.saturating_sub(2);
                let hdr = format!(
                    "{accent}\x1b[48;5;236m\x1b[38;5;75;1m{left_text}\x1b[0;48;5;236m{verdict_str}\x1b[48;5;236m{}\x1b[48;5;70m\x1b[97;1m ▷ \x1b[48;5;236m \x1b[48;5;160m\x1b[97;1m ✕ \x1b[0m",
                    " ".repeat(pad)
                );
                vlines.push((
                    hdr,
                    vec![
                        (1, run_x1.saturating_sub(1), HitAction::ToggleCollapse(i)),
                        (run_x1, run_x1 + 2, HitAction::RunOne(i)),
                        (del_x1, del_x1 + 2, HitAction::DeleteTest(i)),
                    ],
                ));

                if !is_collapsed {
                    vlines.push((
                        format!("{accent}\x1b[38;5;250m Input (i):\x1b[0m"),
                        vec![(1, w, HitAction::EditInput(i))],
                    ));
                    push_box_lines(
                        &mut vlines,
                        accent,
                        &tc.input,
                        w,
                        "\x1b[38;5;252m",
                        Some(HitAction::EditInput(i)),
                        6,
                    );

                    vlines.push((
                        format!("{accent}\x1b[38;5;250m Expected (e):\x1b[0m"),
                        vec![(1, w, HitAction::EditExpected(i))],
                    ));
                    push_box_lines(
                        &mut vlines,
                        accent,
                        &tc.output,
                        w,
                        "\x1b[38;5;252m",
                        Some(HitAction::EditExpected(i)),
                        6,
                    );

                    if let Some(x) = res {
                        if x.verdict != Verdict::Ce {
                            let color = if x.verdict == Verdict::Ac {
                                "\x1b[38;5;114m"
                            } else {
                                "\x1b[38;5;210m"
                            };
                            vlines.push((
                                format!("{accent}\x1b[38;5;250m Actual:\x1b[0m"),
                                vec![(1, w, HitAction::SelectTc(i))],
                            ));
                            push_box_lines(
                                &mut vlines,
                                accent,
                                &x.actual_output,
                                w,
                                color,
                                Some(HitAction::SelectTc(i)),
                                6,
                            );
                        }
                        if !x.stderr.trim().is_empty() {
                            vlines.push((
                                format!("{accent}\x1b[38;5;203m Stderr:\x1b[0m"),
                                vec![],
                            ));
                            push_box_lines(
                                &mut vlines,
                                accent,
                                &x.stderr,
                                w,
                                "\x1b[38;5;217m",
                                None,
                                4,
                            );
                        }
                        if let Some(ref msg) = x.message {
                            let t = truncate_str(&format!(" {msg}"), w.saturating_sub(2));
                            vlines.push((
                                format!("{accent}\x1b[38;5;215m{t}\x1b[0m"),
                                vec![],
                            ));
                        }
                    }
                }
                let end_line = vlines.len().saturating_sub(1);
                if is_sel {
                    sel_range = Some((start_line, end_line));
                }
                vlines.push((String::new(), vec![]));
            }
        } else {
            vlines.push((String::new(), vec![]));
            vlines.push((
                "\x1b[38;5;250m Waiting for Competitive Companion...\x1b[0m".to_string(),
                vec![],
            ));
            vlines.push((
                format!("\x1b[38;5;244m Listening on :{port} & :{cport}\x1b[0m"),
                vec![],
            ));
            vlines.push((
                "\x1b[38;5;244m Click '+' in your browser to import.\x1b[0m".to_string(),
                vec![],
            ));
            vlines.push((
                "\x1b[38;5;244m Press 'p' to browse existing .cph files.\x1b[0m".to_string(),
                vec![],
            ));
        }

        // Auto-scroll to keep the selected testcase card visible
        if self.follow_selection {
            if let Some((s, e)) = sel_range {
                if s < self.scroll_y {
                    self.scroll_y = s;
                } else if e >= self.scroll_y + body_height {
                    if e + 1 - s <= body_height {
                        self.scroll_y = e + 1 - body_height;
                    } else {
                        self.scroll_y = s;
                    }
                }
            }
        }

        let max_scroll = vlines.len().saturating_sub(body_height);
        if self.scroll_y > max_scroll {
            self.scroll_y = max_scroll;
        }

        for row_off in 0..body_height {
            let screen_row = body_start + row_off;
            out.push_str(&format!("\x1b[{screen_row};1H\x1b[2K"));
            if let Some((text, acts)) = vlines.get(self.scroll_y + row_off) {
                out.push_str(text);
                for (x1, x2, act) in acts {
                    self.hits.push(HitBox {
                        row: screen_row,
                        x1: *x1,
                        x2: *x2,
                        action: act.clone(),
                    });
                }
            }
        }

        // Hint line
        let hints = truncate_str(
            " hjkl:Nav  r/R:Run  i/e:Edit  n:+TC  x:Del  s:Sub  ?:Keys",
            w,
        );
        out.push_str(&format!(
            "\x1b[{hint_row};1H\x1b[48;5;235m\x1b[38;5;245m{}\x1b[0m",
            pad_visible(&hints, hints.chars().count(), w)
        ));

        // Status line (+ pending chord indicator)
        let pending_tag = match self.main_pending {
            Some(c) => format!("[{c}] "),
            None => String::new(),
        };
        let st_txt = truncate_str(&format!(" {pending_tag}{}", self.status), w);
        out.push_str(&format!(
            "\x1b[{footer_row};1H\x1b[48;5;233m{}{}\x1b[0m",
            self.status_color,
            pad_visible(&st_txt, st_txt.chars().count(), w)
        ));
    }

    fn render_picker(
        &mut self,
        out: &mut String,
        query: String,
        cursor: usize,
        scroll_y: usize,
        filtering: bool,
    ) {
        let w = self.cols;
        let h = self.rows;
        let list = self.filtered_problems(&query);

        let mode_lbl = if filtering { "FILTER" } else { "NORMAL" };
        let hdr = format!(" Problems ({}) [{mode_lbl}]", list.len());
        out.push_str(&format!(
            "\x1b[1;1H\x1b[48;5;32m\x1b[97;1m{}\x1b[0m",
            pad_visible(&hdr, hdr.chars().count(), w)
        ));

        let search = truncate_str(&format!(" /{query}{}", if filtering { "_" } else { "" }), w);
        out.push_str(&format!(
            "\x1b[2;1H\x1b[48;5;236m\x1b[38;5;221m{}\x1b[0m",
            pad_visible(&search, search.chars().count(), w)
        ));

        let view_h = h.saturating_sub(3).max(1);
        for i in 0..view_h {
            let sr = 3 + i;
            let idx = scroll_y + i;
            out.push_str(&format!("\x1b[{sr};1H\x1b[2K"));
            if let Some((_, name, passed, count)) = list.get(idx) {
                let tag = if *passed > 0 {
                    format!(" [{passed}/{count}]")
                } else {
                    format!(" [{count}]")
                };
                let max_n = w.saturating_sub(tag.chars().count() + 2);
                let line = format!(" {}{}", truncate_str(name, max_n), tag);
                if idx == cursor {
                    out.push_str(&format!(
                        "\x1b[48;5;24m\x1b[97;1m{}\x1b[0m",
                        pad_visible(&line, line.chars().count(), w)
                    ));
                } else {
                    out.push_str(&format!("\x1b[38;5;252m{line}\x1b[0m"));
                }
            }
        }

        let foot = if filtering {
            " Type filter · C-n/C-p move · Esc: NORMAL"
        } else {
            " j/k move · /: filter · Enter: Open · q: Back"
        };
        let f = truncate_str(foot, w);
        out.push_str(&format!(
            "\x1b[{h};1H\x1b[48;5;235m\x1b[38;5;245m{}\x1b[0m",
            pad_visible(&f, f.chars().count(), w)
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_edit(
    w: usize,
    h: usize,
    out: &mut String,
    tc_idx: usize,
    field: EditField,
    lines: &[String],
    cur_row: usize,
    cur_col: usize,
    scroll_y: usize,
    vim: &VimMode,
    msg: &str,
) {
    let fname = match field {
        EditField::Input => "In",
        EditField::Expected => "Exp",
    };
    let (badge, badge_bg) = match vim {
        VimMode::Insert => (" INSERT ", "\x1b[48;5;28m\x1b[97;1m"),
        VimMode::Normal => (" NORMAL ", "\x1b[48;5;24m\x1b[97;1m"),
        VimMode::Command(_) => (" CMD ", "\x1b[48;5;136m\x1b[97;1m"),
    };
    let hdr_l = format!(" TC{} {fname}", tc_idx + 1);
    let btns = " [Save] [Esc] ";
    let used = badge.chars().count() + hdr_l.chars().count() + btns.chars().count();
    let gap = w.saturating_sub(used);
    out.push_str(&format!(
        "\x1b[1;1H{badge_bg}{badge}\x1b[48;5;236m\x1b[97;1m{hdr_l}{}{btns}\x1b[0m",
        " ".repeat(gap)
    ));

    let view_h = h.saturating_sub(2).max(1);
    for i in 0..view_h {
        let sr = 2 + i;
        out.push_str(&format!("\x1b[{sr};1H\x1b[48;5;233m\x1b[2K"));
        if let Some(line) = lines.get(scroll_y + i) {
            let shown = truncate_str(line, w.saturating_sub(2));
            out.push_str(&format!("\x1b[38;5;253m {shown}\x1b[0m"));
        }
    }

    let foot_str = match vim {
        VimMode::Command(cmd) => format!(":{cmd}"),
        _ => format!(" {msg}"),
    };
    let foot = truncate_str(&foot_str, w);
    out.push_str(&format!(
        "\x1b[{h};1H\x1b[48;5;235m\x1b[38;5;249m{}\x1b[0m",
        pad_visible(&foot, foot.chars().count(), w)
    ));

    if matches!(vim, VimMode::Command(_)) {
        let cx = (foot_str.chars().count() + 1).min(w);
        out.push_str(&format!("\x1b[{h};{cx}H\x1b[?25h"));
    } else if cur_row >= scroll_y && cur_row < scroll_y + view_h {
        let cy = 2 + (cur_row - scroll_y);
        let cx = (2 + cur_col).min(w);
        out.push_str(&format!("\x1b[{cy};{cx}H\x1b[?25h"));
    }
}

fn render_help(w: usize, h: usize, out: &mut String) {
    let hdr = " CPH Vim Shortcuts";
    out.push_str(&format!(
        "\x1b[1;1H\x1b[48;5;32m\x1b[97;1m{}\x1b[0m",
        pad_visible(hdr, hdr.chars().count(), w)
    ));

    let rows = [
        "Navigation",
        " j / k        Next / Prev TC",
        " h / l        Collapse / Expand TC",
        " gg / G       First / Last TC",
        " za / zM / zR Toggle / Fold / Open all",
        " H / L        Prev / Next problem",
        " C-d / C-u    Scroll half page",
        "",
        "Actions",
        " r / Enter    Run ALL testcases",
        " R / 1-9      Run selected / TC #",
        " i / e        Edit Input / Expected",
        " I / E        Edit in NORMAL mode",
        " n / a        New testcase (+edit)",
        " x / dd       Delete selected TC",
        " s            Submit (cph-submit)",
        " o            Toggle ONLINE_JUDGE",
        " p / /        Problem picker",
        " v / f / gf   Open solution in Zed",
        " w            Open Web GUI",
        " D            Remove .prob (keep src)",
        " u            Rescan folder",
        " q            Quit",
        "",
        "Editor (Modal Vim)",
        " jj / Esc     INSERT -> NORMAL",
        " hjkl w b 0 $ Motion   o/O new line",
        " :w :wq :q    Save / Exit  (ZZ / ZQ)",
        " C-s          Save & return anytime",
    ];

    let view_h = h.saturating_sub(2);
    for i in 0..view_h {
        let sr = 2 + i;
        out.push_str(&format!("\x1b[{sr};1H\x1b[48;5;233m\x1b[2K"));
        if let Some(line) = rows.get(i) {
            let color = if !line.starts_with(' ') && !line.is_empty() {
                "\x1b[38;5;75;1m "
            } else {
                "\x1b[38;5;252m"
            };
            let shown = truncate_str(line, w.saturating_sub(1));
            out.push_str(&format!("{color}{shown}\x1b[0m"));
        }
    }

    let foot = truncate_str(" Press q / Esc / Enter to close", w);
    out.push_str(&format!(
        "\x1b[{h};1H\x1b[48;5;235m\x1b[38;5;245m{}\x1b[0m",
        pad_visible(&foot, foot.chars().count(), w)
    ));
}

fn push_box_lines(
    vlines: &mut Vec<(String, Vec<(usize, usize, HitAction)>)>,
    accent: &str,
    text: &str,
    w: usize,
    fg: &str,
    click: Option<HitAction>,
    max_lines: usize,
) {
    let inner_w = w.saturating_sub(4).max(8);
    let normalized = text.replace("\r\n", "\n");
    let mut trimmed: Vec<&str> = if normalized.is_empty() {
        vec![""]
    } else {
        normalized.split('\n').collect()
    };
    while trimmed.len() > 1 && trimmed.last().is_some_and(|l| l.is_empty()) {
        trimmed.pop();
    }

    let show = trimmed.len().min(max_lines);
    for line in trimmed.iter().take(show) {
        let shown = truncate_str(line, inner_w);
        let acts = click.clone().map(|a| vec![(1, w, a)]).unwrap_or_default();
        vlines.push((
            format!(
                "{accent} \x1b[48;5;233m{fg} {}\x1b[0m",
                pad_visible(&shown, shown.chars().count(), inner_w + 1)
            ),
            acts,
        ));
    }
    if trimmed.len() > max_lines {
        let more = format!("… ({} more lines)", trimmed.len() - max_lines);
        let shown = truncate_str(&more, inner_w);
        let acts = click.map(|a| vec![(1, w, a)]).unwrap_or_default();
        vlines.push((
            format!(
                "{accent} \x1b[48;5;233m\x1b[38;5;244m {}\x1b[0m",
                pad_visible(&shown, shown.chars().count(), inner_w + 1)
            ),
            acts,
        ));
    }
}

pub fn run_tui(state: Arc<Mutex<AppState>>) -> Result<(), String> {
    let _guard = TermGuard::enter()?;
    let mut app = TuiApp::new(state);
    app.render();

    let mut stdin = io::stdin();
    let mut buf = [0u8; 512];
    loop {
        let mut dirty = app.tick();

        match stdin.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => {
                for ev in decode_events(&buf[..n]) {
                    app.handle_event(ev);
                    dirty = true;
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }

        if app.quit {
            break;
        }
        if dirty {
            app.render();
        }
    }
    Ok(())
}
