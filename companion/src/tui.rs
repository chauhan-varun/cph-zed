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
    Actual,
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
    Diff {
        tc_idx: usize,
        scroll_y: usize,
        pending: Option<char>,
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
                EditField::Actual => st
                    .last_runs
                    .get(&id)
                    .and_then(|lr| lr.results.iter().find(|r| r.index == tc_idx))
                    .map(|r| {
                        if !r.stderr.trim().is_empty() && r.actual_output.trim().is_empty() {
                            r.stderr.clone()
                        } else if !r.stderr.trim().is_empty() {
                            format!("{}\n\n--- STDERR ---\n{}", r.actual_output, r.stderr)
                        } else {
                            r.actual_output.clone()
                        }
                    })
                    .unwrap_or_default(),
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
        let default_msg = if field == EditField::Actual {
            "Read-only · hjkl/gg/G: scroll · q/Esc: back".to_string()
        } else {
            "i: INSERT · :wq/Ctrl+S: save · q/:q: back".to_string()
        };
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
            msg: default_msg,
        };
    }

    fn save_edit_text(&mut self, tc_idx: usize, field: EditField, new_text: String) {
        if field == EditField::Actual {
            return;
        }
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
                EditField::Actual => {}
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

    fn open_diff(&mut self, tc_idx: usize) {
        self.mode = Mode::Diff {
            tc_idx,
            scroll_y: 0,
            pending: None,
        };
    }

    fn diff_data(&self, tc_idx: usize) -> (String, String, Option<Verdict>, Option<u64>) {
        let st = self.state.lock().unwrap();
        let Some(id) = self.current_id.as_ref() else {
            return (String::new(), String::new(), None, None);
        };
        let expected = st
            .problems
            .get(id)
            .and_then(|sp| sp.problem.tests.get(tc_idx))
            .map(|tc| tc.output.clone())
            .unwrap_or_default();
        let res = st
            .last_runs
            .get(id)
            .and_then(|lr| lr.results.iter().find(|r| r.index == tc_idx));
        let (actual, verdict, time_ms) = match res {
            Some(r) => (r.actual_output.clone(), Some(r.verdict.clone()), Some(r.time_ms)),
            None => (String::new(), None, None),
        };
        (expected, actual, verdict, time_ms)
    }

    fn handle_diff_event(&mut self, ev: KeyEvent) {
        let (tc_idx, mut scroll_y, pending) = match &self.mode {
            Mode::Diff {
                tc_idx,
                scroll_y,
                pending,
            } => (*tc_idx, *scroll_y, *pending),
            _ => return,
        };
        let (expected, actual, _, _) = self.diff_data(tc_idx);
        let rows = build_diff_rows(&expected, &actual);
        let view_h = self.rows.saturating_sub(6).max(1);
        let max_scroll = rows.len().saturating_sub(view_h);
        let mut next_pending = None;

        if let Some(p) = pending {
            match (p, &ev) {
                ('g', KeyEvent::Char('g')) => scroll_y = 0,
                (']', KeyEvent::Char('c')) => {
                    if let Some(pos) = rows
                        .iter()
                        .enumerate()
                        .position(|(i, r)| i > scroll_y && r.is_diff)
                    {
                        scroll_y = pos.min(max_scroll);
                    }
                }
                ('[', KeyEvent::Char('c')) => {
                    if let Some(pos) = rows
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(i, r)| *i < scroll_y && r.is_diff)
                        .map(|(i, _)| i)
                    {
                        scroll_y = pos;
                    }
                }
                _ => {}
            }
            self.mode = Mode::Diff {
                tc_idx,
                scroll_y,
                pending: None,
            };
            return;
        }

        match ev {
            KeyEvent::Esc | KeyEvent::Char('q') | KeyEvent::Enter | KeyEvent::Char('=') => {
                self.mode = Mode::Main;
                return;
            }
            KeyEvent::Char('j') | KeyEvent::Down | KeyEvent::WheelDown => {
                scroll_y = (scroll_y + 1).min(max_scroll);
            }
            KeyEvent::Char('k') | KeyEvent::Up | KeyEvent::WheelUp => {
                scroll_y = scroll_y.saturating_sub(1);
            }
            KeyEvent::Ctrl('d') => {
                scroll_y = (scroll_y + (view_h / 2).max(1)).min(max_scroll);
            }
            KeyEvent::Ctrl('u') => {
                scroll_y = scroll_y.saturating_sub((view_h / 2).max(1));
            }
            KeyEvent::Char('G') => {
                scroll_y = max_scroll;
            }
            KeyEvent::Char('g') => next_pending = Some('g'),
            KeyEvent::Char(']') => next_pending = Some(']'),
            KeyEvent::Char('[') => next_pending = Some('['),
            _ => {}
        }

        self.mode = Mode::Diff {
            tc_idx,
            scroll_y,
            pending: next_pending,
        };
    }

    fn render_diff(
        &mut self,
        out: &mut String,
        hdr_title: &str,
        hdr_score: &str,
        hdr_score_fg: &str,
        tc_idx: usize,
        scroll_y: usize,
    ) {
        let w = self.cols;
        let h = self.rows;
        render_header_bar(out, w, hdr_title, hdr_score, hdr_score_fg);
        render_divider(out, 2, w);

        let (expected, actual, verdict, time_ms) = self.diff_data(tc_idx);
        let rows = build_diff_rows(&expected, &actual);
        let diff_count = rows.iter().filter(|r| r.is_diff).count();

        let (v_txt, v_fg) = match verdict {
            Some(Verdict::Ac) => ("AC", FG_GREEN),
            Some(Verdict::Wa) => ("WA", FG_RED),
            Some(Verdict::Tle) => ("TLE", FG_AMBER),
            Some(Verdict::Re) => ("RE", FG_RED),
            Some(Verdict::Ce) => ("CE", FG_RED),
            Some(Verdict::Done) => ("OK", FG_BLUE),
            None => ("UNRUN", FG_MUTED),
        };
        let dur = time_ms.map(|ms| format!("  {ms} ms")).unwrap_or_default();
        let right_stat = if verdict.is_none() {
            "not run yet".to_string()
        } else if diff_count == 0 {
            "identical".to_string()
        } else {
            format!("{diff_count} diff{}", if diff_count == 1 { "" } else { "s" })
        };
        let left_lbl = format!("Diff · TC {:02}  ", tc_idx + 1);
        let left_vis = left_lbl.chars().count() + v_txt.chars().count() + dur.chars().count() + 2;
        let gap = w.saturating_sub(left_vis + right_stat.chars().count() + 2);
        let stat_fg = if diff_count == 0 && verdict.is_some() {
            FG_GREEN
        } else if diff_count > 0 {
            FG_RED
        } else {
            FG_MUTED
        };
        out.push_str(&format!(
            "\x1b[3;1H{BG_ACTIVE}  {FG_TEXT}\x1b[1m{left_lbl}\x1b[22m{v_fg}\x1b[1m{v_txt}\x1b[22m{FG_MUTED}{dur}{}{stat_fg}{right_stat}  \x1b[0m",
            " ".repeat(gap)
        ));
        render_divider(out, 4, w);

        let div_row = h.saturating_sub(1);
        let body_start = 5usize;
        let view_h = div_row.saturating_sub(body_start);
        let inner_w = w.saturating_sub(7).max(6);

        for i in 0..view_h {
            let sr = body_start + i;
            out.push_str(&format!("\x1b[{sr};1H"));
            if let Some(row) = rows.get(scroll_y + i) {
                let shown = truncate_str(&row.text, inner_w);
                let line_no = row
                    .line_no
                    .map(|n| format!("{n:>2}"))
                    .unwrap_or_else(|| "  ".to_string());
                match row.kind {
                    DiffKind::Same => {
                        out.push_str(&format!(
                            "{BG_BASE} {FG_SUBTLE} {line_no}  {FG_MUTED}{}\x1b[0m",
                            pad_visible(&shown, shown.chars().count(), inner_w + 1)
                        ));
                    }
                    DiffKind::Expected => {
                        out.push_str(&format!(
                            "{BG_DIFF_EXP} {FG_GREEN}-{line_no}  {}\x1b[0m",
                            pad_visible(&shown, shown.chars().count(), inner_w + 1)
                        ));
                    }
                    DiffKind::Actual => {
                        out.push_str(&format!(
                            "{BG_RED_PILL} {FG_RED}+{line_no}  {}\x1b[0m",
                            pad_visible(&shown, shown.chars().count(), inner_w + 1)
                        ));
                    }
                }
            } else {
                out.push_str(&full_base_line(w));
            }
        }

        render_divider(out, div_row, w);
        render_statusline(
            out,
            h,
            w,
            "DIFF",
            BG_MODE_NORMAL,
            FG_BLUE,
            "]c/[c:Diff  j/k:Scroll  q:Back",
            &format!("TC {:02} / DIFF", tc_idx + 1),
        );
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
            Mode::Diff { .. } => self.handle_diff_event(ev),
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
                ('g', KeyEvent::Char('d')) => {
                    if test_count > 0 {
                        self.open_diff(self.selected_tc);
                    }
                    return;
                }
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
            KeyEvent::Char('n') => self.add_testcase(),
            KeyEvent::Char('a') => {
                if test_count > 0 {
                    self.open_editor(self.selected_tc, EditField::Actual, VimMode::Normal);
                }
            }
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
            KeyEvent::Char('i') | KeyEvent::Char('I') => {
                if test_count > 0 {
                    self.open_editor(self.selected_tc, EditField::Input, VimMode::Normal);
                }
            }
            KeyEvent::Char('e') | KeyEvent::Char('E') => {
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
            KeyEvent::Char('=') => {
                if test_count > 0 {
                    self.open_diff(self.selected_tc);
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
                            self.open_editor(i, EditField::Input, VimMode::Normal);
                        }
                        HitAction::EditExpected(i) => {
                            self.select_tc(i);
                            self.open_editor(i, EditField::Expected, VimMode::Normal);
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
                                    if *field == EditField::Actual {
                                        *msg = "Read-only (ACTUAL)".to_string();
                                    } else {
                                        *vim = VimMode::Insert;
                                        *msg = "INSERT".to_string();
                                    }
                                }
                                KeyEvent::Char('a') => {
                                    if *field == EditField::Actual {
                                        *msg = "Read-only (ACTUAL)".to_string();
                                    } else {
                                        let len = lines[*row].chars().count();
                                        if *col < len {
                                            *col += 1;
                                        }
                                        *vim = VimMode::Insert;
                                        *msg = "INSERT".to_string();
                                    }
                                }
                                KeyEvent::Char('I') => {
                                    if *field == EditField::Actual {
                                        *msg = "Read-only (ACTUAL)".to_string();
                                    } else {
                                        *col = 0;
                                        *vim = VimMode::Insert;
                                        *msg = "INSERT".to_string();
                                    }
                                }
                                KeyEvent::Char('A') => {
                                    if *field == EditField::Actual {
                                        *msg = "Read-only (ACTUAL)".to_string();
                                    } else {
                                        *col = lines[*row].chars().count();
                                        *vim = VimMode::Insert;
                                        *msg = "INSERT".to_string();
                                    }
                                }
                                KeyEvent::Char('o') => {
                                    if *field == EditField::Actual {
                                        *msg = "Read-only (ACTUAL)".to_string();
                                    } else {
                                        *row += 1;
                                        lines.insert(*row, String::new());
                                        *col = 0;
                                        *vim = VimMode::Insert;
                                        *msg = "INSERT".to_string();
                                    }
                                }
                                KeyEvent::Char('O') => {
                                    if *field == EditField::Actual {
                                        *msg = "Read-only (ACTUAL)".to_string();
                                    } else {
                                        lines.insert(*row, String::new());
                                        *col = 0;
                                        *vim = VimMode::Insert;
                                        *msg = "INSERT".to_string();
                                    }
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
        let mut out = String::with_capacity(12288);
        out.push_str("\x1b[H\x1b[?25l");

        let (hdr_title, hdr_score, hdr_score_fg, total_tcs) = {
            let st = self.state.lock().unwrap();
            let sp = self
                .current_id
                .as_ref()
                .and_then(|id| st.problems.get(id));
            let lr = self
                .current_id
                .as_ref()
                .and_then(|id| st.last_runs.get(id));
            if let Some(sp) = sp {
                let passed = lr.map(|b| b.passed).unwrap_or(0);
                let total = sp.problem.tests.len();
                let fg = if lr.is_none() {
                    FG_MUTED
                } else if passed == total && total > 0 {
                    FG_GREEN
                } else {
                    FG_RED
                };
                (sp.problem.name.clone(), format!("{passed}/{total}"), fg, total)
            } else {
                ("CPH Judge".to_string(), "0/0".to_string(), FG_MUTED, 0)
            }
        };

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
                    &hdr_title,
                    &hdr_score,
                    hdr_score_fg,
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
            Mode::Diff {
                tc_idx, scroll_y, ..
            } => {
                self.render_diff(
                    &mut out,
                    &hdr_title,
                    &hdr_score,
                    hdr_score_fg,
                    *tc_idx,
                    *scroll_y,
                );
            }
            Mode::Help => {
                render_help(self.cols, self.rows, &mut out, &hdr_title, &hdr_score, hdr_score_fg);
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
                let bar = truncate_str(&format!(" {name} [y/N]"), self.cols);
                out.push_str(&format!(
                    "\x1b[{};1H{BG_RED_PILL}{FG_RED}\x1b[1m{}\x1b[0m",
                    self.rows,
                    pad_visible(&bar, bar.chars().count(), self.cols)
                ));
            }
        }
        let _ = total_tcs;

        let mut stdout = io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }

    fn render_main(&mut self, out: &mut String) {
        let w = self.cols;
        let h = self.rows;

        let (port, cport, pending_picked, sp, last_run) = {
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
                picked,
                sp,
                lr,
            )
        };

        // Row 1: Header (Figma: PANEL bg, bold title left, bold score right)
        let (title, score_txt, score_fg) = if let Some(ref sp) = sp {
            let passed = last_run.as_ref().map(|b| b.passed).unwrap_or(0);
            let total = sp.problem.tests.len();
            let fg = if last_run.is_none() {
                FG_MUTED
            } else if passed == total && total > 0 {
                FG_GREEN
            } else {
                FG_RED
            };
            (sp.problem.name.as_str(), format!("{passed}/{total}"), fg)
        } else {
            ("CPH Judge", format!(":{port}"), FG_MUTED)
        };
        render_header_bar(out, w, title, &score_txt, score_fg);

        // Row 2: Divider
        render_divider(out, 2, w);

        let body_start = 3usize;
        let div_row = h.saturating_sub(1);
        let footer_row = h;
        let body_height = div_row.saturating_sub(body_start);

        let mut vlines: Vec<(String, Vec<(usize, usize, HitAction)>)> = Vec::new();
        let mut sel_range: Option<(usize, usize)> = None;

        // Card outer horizontal width inside 1-col padding on each side when wide enough.
        let card_pad = if w >= 30 { 1 } else { 0 };
        let card_w = w.saturating_sub(card_pad * 2).max(16);

        if let Some(ref sp) = sp {
            // Optional subtle compile error block
            if let Some(ref lr) = last_run {
                if let Some(ref ce) = lr.compile_error {
                    let inner_w = card_w.saturating_sub(4);
                    vlines.push((
                        format!(
                            "{BG_BASE}{}{FG_RED}┌{}┐\x1b[0m",
                            " ".repeat(card_pad),
                            "─".repeat(card_w.saturating_sub(2))
                        ),
                        vec![],
                    ));
                    vlines.push((
                        format!(
                            "{BG_BASE}{}{FG_RED}│{BG_PANEL} \x1b[1m{}{BG_PANEL} {FG_RED}│\x1b[0m",
                            " ".repeat(card_pad),
                            pad_visible("COMPILE ERROR", 13, inner_w)
                        ),
                        vec![],
                    ));
                    for line in ce.lines().take(10) {
                        let t = truncate_str(line, inner_w);
                        vlines.push((
                            format!(
                                "{BG_BASE}{}{FG_RED}│{BG_PANEL} {FG_TEXT}{}{BG_PANEL} {FG_RED}│\x1b[0m",
                                " ".repeat(card_pad),
                                pad_visible(&t, t.chars().count(), inner_w)
                            ),
                            vec![],
                        ));
                    }
                    vlines.push((
                        format!(
                            "{BG_BASE}{}{FG_RED}└{}┘\x1b[0m",
                            " ".repeat(card_pad),
                            "─".repeat(card_w.saturating_sub(2))
                        ),
                        vec![],
                    ));
                    vlines.push((full_base_line(w), vec![]));
                }
            }

            if sp.problem.tests.is_empty() {
                let msg = "No testcases. Press 'n' to add one.";
                let t = truncate_str(msg, w.saturating_sub(2));
                vlines.push((
                    format!("{BG_BASE}{FG_MUTED} {}\x1b[0m", pad_visible(&t, t.chars().count(), w.saturating_sub(1))),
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

                let (card_bg, border_fg) = if is_sel {
                    (BG_ACTIVE, FG_LINE_ACTIVE)
                } else {
                    (BG_PANEL, FG_LINE)
                };
                let pad_l = " ".repeat(card_pad);
                let inner_w = card_w.saturating_sub(4);
                let top_border = format!(
                    "{BG_BASE}{pad_l}{border_fg}┌{}┐\x1b[0m",
                    "─".repeat(card_w.saturating_sub(2))
                );
                let bot_border = format!(
                    "{BG_BASE}{pad_l}{border_fg}└{}┘\x1b[0m",
                    "─".repeat(card_w.saturating_sub(2))
                );
                let mid_divider = format!(
                    "{BG_BASE}{pad_l}{border_fg}│{card_bg} {FG_LINE}{}{card_bg} {border_fg}│\x1b[0m",
                    "─".repeat(inner_w)
                );

                vlines.push((top_border, vec![]));

                let chev = if is_collapsed { ">" } else { "v" };
                let tc_title = format!("{chev} TC {:02}", i + 1);
                let (verdict_txt, verdict_fg, dur_txt) = match res {
                    Some(x) => match x.verdict {
                        Verdict::Ac => ("AC", FG_GREEN, format!("{} ms", x.time_ms)),
                        Verdict::Wa => ("WA", FG_RED, format!("{} ms", x.time_ms)),
                        Verdict::Tle => ("TLE", FG_AMBER, format!("{} ms", x.time_ms)),
                        Verdict::Re => ("RE", FG_RED, format!("{} ms", x.time_ms)),
                        Verdict::Ce => ("CE", FG_RED, String::new()),
                        Verdict::Done => ("OK", FG_BLUE, format!("{} ms", x.time_ms)),
                    },
                    None => ("", FG_MUTED, String::new()),
                };

                let mut header_vis = tc_title.chars().count();
                let mut header_body = format!("{FG_TEXT}\x1b[1m{tc_title}\x1b[22m");
                if !verdict_txt.is_empty() {
                    header_body.push_str(&format!("  {verdict_fg}\x1b[1m{verdict_txt}\x1b[22m"));
                    header_vis += 2 + verdict_txt.chars().count();
                }
                if !dur_txt.is_empty() {
                    header_body.push_str(&format!("  {FG_MUTED}{dur_txt}"));
                    header_vis += 2 + dur_txt.chars().count();
                }
                let fill = inner_w.saturating_sub(header_vis);
                let hdr_line = format!(
                    "{BG_BASE}{pad_l}{border_fg}│{card_bg} {header_body}{}{card_bg} {border_fg}│\x1b[0m",
                    " ".repeat(fill)
                );
                vlines.push((hdr_line, vec![(1, w, HitAction::ToggleCollapse(i))]));

                if !is_collapsed {
                    vlines.push((mid_divider, vec![]));

                    push_card_section(
                        &mut vlines,
                        &pad_l,
                        card_bg,
                        border_fg,
                        inner_w,
                        "INPUT",
                        &tc.input,
                        FG_TEXT,
                        BG_BASE,
                        None,
                        Some(HitAction::EditInput(i)),
                        6,
                    );
                    push_card_section(
                        &mut vlines,
                        &pad_l,
                        card_bg,
                        border_fg,
                        inner_w,
                        "EXPECTED",
                        &tc.output,
                        FG_TEXT,
                        BG_BASE,
                        None,
                        Some(HitAction::EditExpected(i)),
                        6,
                    );

                    if let Some(x) = res {
                        if x.verdict != Verdict::Ce {
                            let actual_fg = if x.verdict == Verdict::Ac {
                                FG_GREEN
                            } else if x.verdict == Verdict::Done {
                                FG_BLUE
                            } else {
                                FG_RED
                            };
                            push_card_section(
                                &mut vlines,
                                &pad_l,
                                card_bg,
                                border_fg,
                                inner_w,
                                "ACTUAL",
                                &x.actual_output,
                                actual_fg,
                                BG_BASE,
                                None,
                                Some(HitAction::SelectTc(i)),
                                6,
                            );
                        }
                        if !x.stderr.trim().is_empty() {
                            push_card_section(
                                &mut vlines,
                                &pad_l,
                                card_bg,
                                border_fg,
                                inner_w,
                                "STDERR",
                                &x.stderr,
                                FG_RED,
                                BG_BASE,
                                None,
                                None,
                                4,
                            );
                        }
                        if let Some(ref msg) = x.message {
                            let t = truncate_str(msg, inner_w);
                            vlines.push((
                                format!(
                                    "{BG_BASE}{pad_l}{border_fg}│{card_bg} {FG_AMBER}{}{card_bg} {border_fg}│\x1b[0m",
                                    pad_visible(&t, t.chars().count(), inner_w)
                                ),
                                vec![],
                            ));
                        }
                    }
                }

                vlines.push((bot_border, vec![]));
                let end_line = vlines.len().saturating_sub(1);
                if is_sel {
                    sel_range = Some((start_line, end_line));
                }
            }
        } else {
            vlines.push((full_base_line(w), vec![]));
            for line in [
                "Waiting for Competitive Companion...",
                &format!("Listening on :{port} & :{cport}"),
                "Click 'Send to editor' in your browser to import.",
                "Press 'p' to open the problem list, '?' for keymap.",
            ] {
                let t = truncate_str(line, w.saturating_sub(4));
                vlines.push((
                    format!(
                        "{BG_BASE}{FG_MUTED}  {}\x1b[0m",
                        pad_visible(&t, t.chars().count(), w.saturating_sub(2))
                    ),
                    vec![],
                ));
            }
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
            out.push_str(&format!("\x1b[{screen_row};1H"));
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
            } else {
                out.push_str(&full_base_line(w));
            }
        }

        // Bottom divider
        render_divider(out, div_row, w);

        // Statusline (Figma: PANEL bg, mode badge left, transient status middle, TC 01 / 02 right)
        let right_pos = if let Some(ref sp) = sp {
            let total = sp.problem.tests.len();
            if total > 0 {
                format!("TC {:02} / {:02}", (self.selected_tc + 1).min(total), total)
            } else {
                "NO TESTS".to_string()
            }
        } else {
            format!(":{port}")
        };
        let mut status_msg = String::new();
        if let Some(c) = self.main_pending {
            status_msg.push_str(&format!("[{c}] "));
        }
        if self.running {
            status_msg.push_str("Running…");
        } else if let (Some(ref sp), Some((ref pid, picked))) = (&sp, &pending_picked) {
            if pid == &sp.id && self.status.is_empty() {
                status_msg.push_str(if *picked {
                    "Picked up by browser"
                } else {
                    "Queued for submit"
                });
            } else {
                status_msg.push_str(&self.status);
            }
        } else {
            status_msg.push_str(&self.status);
        }
        render_statusline(
            out,
            footer_row,
            w,
            "NORMAL",
            BG_MODE_NORMAL,
            FG_BLUE,
            &status_msg,
            &right_pos,
        );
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

        render_header_bar(
            out,
            w,
            &format!("Problems ({})", list.len()),
            if filtering { "FILTER" } else { "LIST" },
            FG_BLUE,
        );
        render_divider(out, 2, w);

        let search = truncate_str(&format!(" /{query}{}", if filtering { "▏" } else { "" }), w);
        out.push_str(&format!(
            "\x1b[3;1H{BG_ACTIVE}{FG_AMBER}{}\x1b[0m",
            pad_visible(&search, search.chars().count(), w)
        ));

        let div_row = h.saturating_sub(1);
        let view_h = div_row.saturating_sub(4);
        for i in 0..view_h {
            let sr = 4 + i;
            let idx = scroll_y + i;
            out.push_str(&format!("\x1b[{sr};1H"));
            if let Some((_, name, passed, count)) = list.get(idx) {
                let tag = if *passed > 0 {
                    format!("{passed}/{count}")
                } else {
                    format!("{count}")
                };
                let max_n = w.saturating_sub(tag.chars().count() + 4);
                let shown = truncate_str(name, max_n);
                let gap = w.saturating_sub(shown.chars().count() + tag.chars().count() + 3);
                if idx == cursor {
                    let tag_fg = if *passed == *count && *count > 0 {
                        FG_GREEN
                    } else {
                        FG_TEXT
                    };
                    out.push_str(&format!(
                        "{BG_ACTIVE}{FG_BLUE}▎{FG_TEXT}\x1b[1m {shown}\x1b[22m{}{tag_fg}{tag} \x1b[0m",
                        " ".repeat(gap)
                    ));
                } else {
                    out.push_str(&format!(
                        "{BG_BASE}  {FG_TEXT}{shown}{}{FG_MUTED}{tag} \x1b[0m",
                        " ".repeat(gap)
                    ));
                }
            } else {
                out.push_str(&full_base_line(w));
            }
        }

        render_divider(out, div_row, w);
        let (mode_lbl, mode_bg, mode_fg, hint) = if filtering {
            ("INSERT", BG_MODE_INSERT, FG_AMBER, "Type filter · Esc: normal")
        } else {
            ("NORMAL", BG_MODE_NORMAL, FG_BLUE, "j/k · / filter · Enter · q")
        };
        render_statusline(out, h, w, mode_lbl, mode_bg, mode_fg, hint, "PICKER");
    }
}

// ---- Figma Design Palette (TrueColor ANSI) ----
const BG_BASE: &str = "\x1b[48;2;12;17;24m"; // #0c1118
const BG_PANEL: &str = "\x1b[48;2;17;25;35m"; // #111923
const BG_ACTIVE: &str = "\x1b[48;2;20;33;49m"; // #142131
const BG_MODE_NORMAL: &str = "\x1b[48;2;41;72;106m"; // #29486a
const BG_MODE_INSERT: &str = "\x1b[48;2;107;81;44m"; // #6b512c
const BG_RED_PILL: &str = "\x1b[48;2;64;29;34m";
const BG_DIFF_EXP: &str = "\x1b[48;2;22;46;31m";

enum DiffKind {
    Same,
    Expected,
    Actual,
}

struct DiffRow {
    kind: DiffKind,
    line_no: Option<usize>,
    text: String,
    is_diff: bool,
}

fn build_diff_rows(expected: &str, actual: &str) -> Vec<DiffRow> {
    let split_lines = |s: &str| -> Vec<String> {
        let norm = s.replace("\r\n", "\n");
        let mut v: Vec<String> = if norm.is_empty() {
            Vec::new()
        } else {
            norm.split('\n').map(|l| l.to_string()).collect()
        };
        while v.last().is_some_and(|l| l.is_empty()) {
            v.pop();
        }
        v
    };
    let exp = split_lines(expected);
    let act = split_lines(actual);
    let n = exp.len().max(act.len());
    if n == 0 {
        return vec![DiffRow {
            kind: DiffKind::Same,
            line_no: None,
            text: "(empty output)".to_string(),
            is_diff: false,
        }];
    }
    let mut rows = Vec::new();
    for i in 0..n {
        let e = exp.get(i).map(|s| s.as_str());
        let a = act.get(i).map(|s| s.as_str());
        if e == a {
            rows.push(DiffRow {
                kind: DiffKind::Same,
                line_no: Some(i + 1),
                text: e.unwrap_or("").to_string(),
                is_diff: false,
            });
        } else {
            if let Some(el) = e {
                rows.push(DiffRow {
                    kind: DiffKind::Expected,
                    line_no: Some(i + 1),
                    text: el.to_string(),
                    is_diff: true,
                });
            }
            if let Some(al) = a {
                rows.push(DiffRow {
                    kind: DiffKind::Actual,
                    line_no: Some(i + 1),
                    text: al.to_string(),
                    is_diff: true,
                });
            }
        }
    }
    rows
}

const FG_TEXT: &str = "\x1b[38;2;220;230;242m"; // #dce6f2
const FG_MUTED: &str = "\x1b[38;2;155;174;192m"; // #9baec0
const FG_SUBTLE: &str = "\x1b[38;2;119;137;158m"; // #77899e
const FG_LINE: &str = "\x1b[38;2;40;52;68m"; // #283444
const FG_LINE_ACTIVE: &str = "\x1b[38;2;67;109;154m"; // #436d9a
const FG_GREEN: &str = "\x1b[38;2;157;226;167m"; // #9de2a7
const FG_RED: &str = "\x1b[38;2;240;134;137m"; // #f08689
const FG_BLUE: &str = "\x1b[38;2;124;183;255m"; // #7cb7ff
const FG_AMBER: &str = "\x1b[38;2;245;196;119m"; // #f5c477

fn full_base_line(w: usize) -> String {
    format!("{BG_BASE}{}\x1b[0m", " ".repeat(w))
}

fn render_header_bar(out: &mut String, w: usize, title: &str, right: &str, right_fg: &str) {
    let right_vis = right.chars().count();
    let max_title = w.saturating_sub(right_vis + 4).max(4);
    let shown = truncate_str(title, max_title);
    let gap = w.saturating_sub(shown.chars().count() + right_vis + 3);
    out.push_str(&format!(
        "\x1b[1;1H{BG_PANEL} {FG_TEXT}\x1b[1m{shown}\x1b[22m{}{right_fg}\x1b[1m{right}\x1b[22m \x1b[0m",
        " ".repeat(gap)
    ));
}

fn render_divider(out: &mut String, row: usize, w: usize) {
    out.push_str(&format!(
        "\x1b[{row};1H{BG_BASE}{FG_LINE}{}\x1b[0m",
        "─".repeat(w)
    ));
}

#[allow(clippy::too_many_arguments)]
fn render_statusline(
    out: &mut String,
    row: usize,
    w: usize,
    mode: &str,
    mode_bg: &str,
    mode_fg: &str,
    msg: &str,
    right: &str,
) {
    let badge = format!(" {mode} ");
    let badge_vis = badge.chars().count();
    let right_vis = right.chars().count();
    let avail_msg = w.saturating_sub(badge_vis + right_vis + 5);
    let shown_msg = if !msg.trim().is_empty() && avail_msg > 2 {
        format!(" {}", truncate_str(msg.trim(), avail_msg))
    } else {
        String::new()
    };
    let msg_vis = shown_msg.chars().count();
    let gap = w.saturating_sub(badge_vis + msg_vis + right_vis + 3);
    out.push_str(&format!(
        "\x1b[{row};1H{BG_PANEL} {mode_bg}{mode_fg}\x1b[1m{badge}\x1b[22m{BG_PANEL}{FG_MUTED}{shown_msg}{}{FG_MUTED}{right} \x1b[0m",
        " ".repeat(gap)
    ));
}

#[allow(clippy::too_many_arguments)]
fn push_card_section(
    vlines: &mut Vec<(String, Vec<(usize, usize, HitAction)>)>,
    pad_l: &str,
    card_bg: &str,
    border_fg: &str,
    inner_w: usize,
    label: &str,
    text: &str,
    content_fg: &str,
    well_bg: &str,
    well_border: Option<&str>,
    click: Option<HitAction>,
    max_lines: usize,
) {
    let lbl_acts = click.clone().map(|a| vec![(1, inner_w + 4, a)]).unwrap_or_default();
    vlines.push((
        format!(
            "{BG_BASE}{pad_l}{border_fg}│{card_bg} {FG_MUTED}\x1b[1m{}\x1b[22m{card_bg} {border_fg}│\x1b[0m",
            pad_visible(label, label.chars().count(), inner_w)
        ),
        lbl_acts,
    ));

    let normalized = text.replace("\r\n", "\n");
    let mut trimmed: Vec<&str> = if normalized.is_empty() {
        vec![""]
    } else {
        normalized.split('\n').collect()
    };
    while trimmed.len() > 1 && trimmed.last().is_some_and(|l| l.is_empty()) {
        trimmed.pop();
    }

    let box_inner = inner_w.saturating_sub(2).max(4);
    let show = trimmed.len().min(max_lines);
    if let Some(wb) = well_border {
        vlines.push((
            format!(
                "{BG_BASE}{pad_l}{border_fg}│{card_bg} {wb}┌{}┐{card_bg} {border_fg}│\x1b[0m",
                "─".repeat(inner_w.saturating_sub(2))
            ),
            vec![],
        ));
        for line in trimmed.iter().take(show) {
            let shown = truncate_str(line, box_inner.saturating_sub(1));
            let acts = click.clone().map(|a| vec![(1, inner_w + 4, a)]).unwrap_or_default();
            vlines.push((
                format!(
                    "{BG_BASE}{pad_l}{border_fg}│{card_bg} {wb}│{well_bg} {content_fg}{}{well_bg}{wb}│{card_bg} {border_fg}│\x1b[0m",
                    pad_visible(&shown, shown.chars().count(), box_inner.saturating_sub(1))
                ),
                acts,
            ));
        }
        vlines.push((
            format!(
                "{BG_BASE}{pad_l}{border_fg}│{card_bg} {wb}└{}┘{card_bg} {border_fg}│\x1b[0m",
                "─".repeat(inner_w.saturating_sub(2))
            ),
            vec![],
        ));
    } else {
        for line in trimmed.iter().take(show) {
            let shown = truncate_str(line, box_inner);
            let acts = click.clone().map(|a| vec![(1, inner_w + 4, a)]).unwrap_or_default();
            vlines.push((
                format!(
                    "{BG_BASE}{pad_l}{border_fg}│{card_bg} {well_bg} {content_fg}{} {card_bg} {border_fg}│\x1b[0m",
                    pad_visible(&shown, shown.chars().count(), box_inner)
                ),
                acts,
            ));
        }
    }

    if trimmed.len() > max_lines {
        let more = format!("… ({} more lines)", trimmed.len() - max_lines);
        let shown = truncate_str(&more, box_inner);
        let acts = click.map(|a| vec![(1, inner_w + 4, a)]).unwrap_or_default();
        vlines.push((
            format!(
                "{BG_BASE}{pad_l}{border_fg}│{card_bg} {well_bg} {FG_MUTED}{} {card_bg} {border_fg}│\x1b[0m",
                pad_visible(&shown, shown.chars().count(), box_inner)
            ),
            acts,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_edit(
    w: usize,
    h: usize,
    out: &mut String,
    hdr_title: &str,
    hdr_score: &str,
    hdr_score_fg: &str,
    tc_idx: usize,
    field: EditField,
    lines: &[String],
    cur_row: usize,
    cur_col: usize,
    scroll_y: usize,
    vim: &VimMode,
    msg: &str,
) {
    render_header_bar(out, w, hdr_title, hdr_score, hdr_score_fg);
    render_divider(out, 2, w);

    let fname = match field {
        EditField::Input => "INPUT",
        EditField::Expected => "EXPECTED",
        EditField::Actual => "ACTUAL",
    };
    let div_row = h.saturating_sub(1);
    let inner_w = w.saturating_sub(4).max(8);

    // Card header inside edit view
    out.push_str(&format!(
        "\x1b[3;1H{BG_BASE} {FG_LINE_ACTIVE}┌{}┐\x1b[0m",
        "─".repeat(w.saturating_sub(4).max(2))
    ));
    let tc_lbl = format!("v TC {:02}  {fname}", tc_idx + 1);
    out.push_str(&format!(
        "\x1b[4;1H{BG_BASE} {FG_LINE_ACTIVE}│{BG_ACTIVE} {FG_TEXT}\x1b[1m{}\x1b[22m{BG_ACTIVE} {FG_LINE_ACTIVE}│\x1b[0m",
        pad_visible(&tc_lbl, tc_lbl.chars().count(), inner_w.saturating_sub(2))
    ));
    out.push_str(&format!(
        "\x1b[5;1H{BG_BASE} {FG_LINE_ACTIVE}├{}┤\x1b[0m",
        "─".repeat(w.saturating_sub(4).max(2))
    ));

    let view_start = 6usize;
    let view_end = div_row.saturating_sub(1);
    let view_h = view_end.saturating_sub(view_start).max(1);
    let text_w = inner_w.saturating_sub(2).max(4);

    for i in 0..view_h {
        let sr = view_start + i;
        let line_text = lines.get(scroll_y + i).map(|s| s.as_str()).unwrap_or("");
        let shown = truncate_str(line_text, text_w);
        out.push_str(&format!(
            "\x1b[{sr};1H{BG_BASE} {FG_LINE_ACTIVE}│{BG_ACTIVE} {FG_TEXT}{}{BG_ACTIVE} {FG_LINE_ACTIVE}│\x1b[0m",
            pad_visible(&shown, shown.chars().count(), text_w)
        ));
    }

    out.push_str(&format!(
        "\x1b[{view_end};1H{BG_BASE} {FG_LINE_ACTIVE}└{}┘\x1b[0m",
        "─".repeat(w.saturating_sub(4).max(2))
    ));
    render_divider(out, div_row, w);

    let right_pos = format!("TC {:02} / {fname}", tc_idx + 1);
    match vim {
        VimMode::Command(cmd) => {
            let line = truncate_str(&format!(":{cmd}"), w);
            out.push_str(&format!(
                "\x1b[{h};1H{BG_PANEL}{FG_AMBER}{}\x1b[0m",
                pad_visible(&line, line.chars().count(), w)
            ));
            let cx = (format!(":{cmd}").chars().count() + 1).min(w);
            out.push_str(&format!("\x1b[{h};{cx}H\x1b[?25h"));
        }
        VimMode::Insert => {
            render_statusline(out, h, w, "INSERT", BG_MODE_INSERT, FG_AMBER, msg, &right_pos);
            if cur_row >= scroll_y && cur_row < scroll_y + view_h {
                let cy = view_start + (cur_row - scroll_y);
                let cx = (4 + cur_col).min(w.saturating_sub(2));
                out.push_str(&format!("\x1b[{cy};{cx}H\x1b[?25h"));
            }
        }
        VimMode::Normal => {
            render_statusline(out, h, w, "NORMAL", BG_MODE_NORMAL, FG_BLUE, msg, &right_pos);
            if cur_row >= scroll_y && cur_row < scroll_y + view_h {
                let cy = view_start + (cur_row - scroll_y);
                let cx = (4 + cur_col).min(w.saturating_sub(2));
                out.push_str(&format!("\x1b[{cy};{cx}H\x1b[?25h"));
            }
        }
    }
}

fn render_help(
    w: usize,
    h: usize,
    out: &mut String,
    hdr_title: &str,
    hdr_score: &str,
    hdr_score_fg: &str,
) {
    render_header_bar(out, w, hdr_title, hdr_score, hdr_score_fg);
    render_divider(out, 2, w);

    let div_row = h.saturating_sub(1);
    let inner_w = w.saturating_sub(4).max(8);

    enum HelpRow<'a> {
        Title(&'a str, &'a str),
        Section(&'a str),
        Key(&'a str, &'a str),
        Divider,
        Note(&'a str),
    }

    let rows = [
        HelpRow::Title("Keyboard shortcuts", "Esc / ?"),
        HelpRow::Section("NAVIGATION"),
        HelpRow::Key("j / k", "Next / previous test"),
        HelpRow::Key("h / l", "Collapse / expand"),
        HelpRow::Key("Enter", "Toggle / run test"),
        HelpRow::Key("gg / G", "First / last test"),
        HelpRow::Divider,
        HelpRow::Section("JUDGE ACTIONS"),
        HelpRow::Key("r / R", "Run all / run selected"),
        HelpRow::Key("n", "Add test case"),
        HelpRow::Key("s", "Submit solution"),
        HelpRow::Key("dd", "Delete selected (confirm)"),
        HelpRow::Divider,
        HelpRow::Section("EDIT MODE"),
        HelpRow::Key("i / e / a", "Open input / expected / actual"),
        HelpRow::Key("i (inside)", "Enter INSERT mode"),
        HelpRow::Key("Esc / jj", "Return to normal mode"),
        HelpRow::Divider,
        HelpRow::Section("OPEN & HELP"),
        HelpRow::Key("p / v", "Problem list / Zed"),
        HelpRow::Key("w / o", "Web / online judge"),
        HelpRow::Key("?", "Toggle this keymap"),
        HelpRow::Divider,
        HelpRow::Section("DIFF & NAVIGATION"),
        HelpRow::Key("gd / =", "Open output diff"),
        HelpRow::Key("]c / [c", "Next / prev diff hunk"),
        HelpRow::Key("Ctrl+d/u", "Scroll half a page"),
        HelpRow::Key("H / L", "Prev / next problem"),
        HelpRow::Key("D", "Remove .prob (keep src)"),
        HelpRow::Note("INSERT accepts literal input; Esc exits."),
    ];

    let view_h = div_row.saturating_sub(3);
    for i in 0..view_h {
        let sr = 3 + i;
        out.push_str(&format!("\x1b[{sr};1H"));
        if let Some(row) = rows.get(i) {
            match row {
                HelpRow::Title(left, right) => {
                    let gap = inner_w.saturating_sub(left.chars().count() + right.chars().count());
                    out.push_str(&format!(
                        "{BG_BASE}  {FG_TEXT}\x1b[1m{left}\x1b[22m{}{FG_BLUE}{right}  \x1b[0m",
                        " ".repeat(gap)
                    ));
                }
                HelpRow::Section(s) => {
                    let t = truncate_str(s, inner_w);
                    out.push_str(&format!(
                        "{BG_BASE}  {FG_SUBTLE}\x1b[1m{}\x1b[22m  \x1b[0m",
                        pad_visible(&t, t.chars().count(), inner_w)
                    ));
                }
                HelpRow::Key(k, desc) => {
                    let kw = 10usize.min(inner_w / 3);
                    let dw = inner_w.saturating_sub(kw + 2);
                    let d = truncate_str(desc, dw);
                    out.push_str(&format!(
                        "{BG_BASE}  {FG_BLUE}\x1b[1m{}\x1b[22m  {FG_TEXT}{}  \x1b[0m",
                        pad_visible(k, k.chars().count(), kw),
                        pad_visible(&d, d.chars().count(), dw)
                    ));
                }
                HelpRow::Divider => {
                    out.push_str(&format!(
                        "{BG_BASE}  {FG_LINE}{}  \x1b[0m",
                        "─".repeat(inner_w)
                    ));
                }
                HelpRow::Note(n) => {
                    let t = truncate_str(n, inner_w);
                    out.push_str(&format!(
                        "{BG_BASE}  {FG_MUTED}{}  \x1b[0m",
                        pad_visible(&t, t.chars().count(), inner_w)
                    ));
                }
            }
        } else {
            out.push_str(&full_base_line(w));
        }
    }

    render_divider(out, div_row, w);
    render_statusline(out, h, w, "NORMAL", BG_MODE_NORMAL, FG_BLUE, "", "KEYMAP");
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
