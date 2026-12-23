//! cph-companion: Local HTTP server, test runner, cph-submit bridge, and CPH-style GUI for Zed.

mod http;
mod model;
mod runner;
mod storage;
mod tui;

use crate::http::{read_request, write_response, HttpRequest, HttpResponse};
use crate::model::{
    now_ms, CphSubmitResponse, CustomChecker, PendingSubmit, Problem, ProblemDetail,
    ProblemSummary, RunBatchResult, Settings, TestCase,
};
use crate::storage::{
    delete_stored_problem, load_settings, normalize_language, save_incoming_problem, save_settings,
    scan_problems, update_checker, update_tests, StorageLayout, StoredProblem,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const UI_HTML: &str = include_str!("ui.html");

#[derive(Clone)]
pub(crate) struct Config {
    pub host: String,
    pub port: u16,
    pub companion_port: u16,
    pub dir: PathBuf,
    pub layout: StorageLayout,
    pub open_browser: bool,
    pub tui: bool,
}

pub(crate) struct AppState {
    pub config: Config,
    pub settings: Settings,
    pub problems: HashMap<String, StoredProblem>,
    pub last_runs: HashMap<String, RunBatchResult>,
    pub pending_submit: Option<PendingSubmit>,
    pub version: u64,
    pub focus_seq: u64,
    pub latest_problem_id: Option<String>,
    pub companion_listening: bool,
}

impl AppState {
    pub fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    pub fn reload_from_disk(&mut self) {
        let scanned = scan_problems(&self.config.dir, &self.settings.default_language);
        let mut map = HashMap::new();
        for p in scanned {
            map.insert(p.id.clone(), p);
        }
        self.problems = map;
        self.bump();
    }

    pub fn summaries(&self) -> Vec<ProblemSummary> {
        let mut list: Vec<ProblemSummary> = self
            .problems
            .values()
            .map(|sp| {
                let (passed, run_count) = match self.last_runs.get(&sp.id) {
                    Some(run) => (run.passed, run.results.len()),
                    None => (0, 0),
                };
                ProblemSummary {
                    id: sp.id.clone(),
                    name: sp.problem.name.clone(),
                    group: sp.problem.group.clone(),
                    url: sp.problem.url.clone(),
                    time_limit: sp.problem.time_limit,
                    memory_limit: sp.problem.memory_limit,
                    test_count: sp.problem.tests.len(),
                    solution_file: sp.solution_file.to_string_lossy().to_string(),
                    language: sp.language.clone(),
                    passed,
                    run_count,
                    updated_at_ms: sp.updated_at_ms,
                }
            })
            .collect();
        list.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        list
    }

    pub fn detail(&self, id: &str) -> Option<ProblemDetail> {
        let sp = self.problems.get(id)?;
        Some(ProblemDetail {
            id: sp.id.clone(),
            dir: sp.dir.to_string_lossy().to_string(),
            solution_file: sp.solution_file.to_string_lossy().to_string(),
            language: sp.language.clone(),
            submit_url: sp.problem.submit_url(),
            storage_mode: sp.storage_mode().to_string(),
            problem: sp.problem.clone(),
            last_run: self.last_runs.get(id).cloned(),
            updated_at_ms: sp.updated_at_ms,
        })
    }
}

#[derive(Deserialize)]
struct UpdateTestsBody {
    tests: Vec<TestCase>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RunBody {
    test_index: Option<usize>,
    only_failed: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ImportBody {
    json: String,
    language: Option<String>,
}

#[derive(Deserialize)]
struct FocusFileBody {
    file: String,
}

fn main() {
    let (config, cli_lang, focus_file, gui_only) = parse_args();
    if let Some(target) = focus_file {
        if let Err(e) = send_focus_request(&config.host, config.port, &target) {
            eprintln!("cph-companion --focus: {e}");
            std::process::exit(1);
        }
        return;
    }
    if gui_only {
        if let Err(e) = launch_gui_detached(&config, cli_lang.as_deref()) {
            eprintln!("cph-companion --gui: {e}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = std::fs::create_dir_all(&config.dir) {
        eprintln!("Warning: could not create workspace dir {:?}: {e}", config.dir);
    }

    let settings = load_settings(&config.dir, cli_lang.as_deref());
    let scanned = scan_problems(&config.dir, &settings.default_language);
    let mut problems = HashMap::new();
    let latest_problem_id = scanned.first().map(|p| p.id.clone());
    for sp in scanned {
        problems.insert(sp.id.clone(), sp);
    }

    let main_addr = format!("{}:{}", config.host, config.port);
    let main_listener = TcpListener::bind(&main_addr).unwrap_or_else(|e| {
        eprintln!("Error: failed to bind main server on {main_addr}: {e}");
        std::process::exit(1);
    });

    // Optional second listener on Competitive Companion default port (10045).
    let companion_listener = if config.companion_port != 0 && config.companion_port != config.port {
        let addr = format!("{}:{}", config.host, config.companion_port);
        match TcpListener::bind(&addr) {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!(
                    "Warning: could not bind companion port {addr}: {e} (port {} still accepts Competitive Companion POSTs)",
                    config.port
                );
                None
            }
        }
    } else {
        None
    };

    let state = Arc::new(Mutex::new(AppState {
        config: config.clone(),
        settings,
        problems,
        last_runs: HashMap::new(),
        pending_submit: None,
        version: 1,
        focus_seq: 0,
        latest_problem_id,
        companion_listening: companion_listener.is_some() || config.companion_port == config.port,
    }));

    if !config.tui {
        println!("CPH Companion for Zed");
        println!("  GUI & API : http://{}:{}", config.host, config.port);
        println!(
            "  cph-submit: http://{}:{}/getSubmit",
            config.host, config.port
        );
        if companion_listener.is_some() {
            println!(
                "  Companion : http://{}:{} (and :{})",
                config.host, config.companion_port, config.port
            );
        } else {
            println!("  Companion : http://{}:{}", config.host, config.port);
        }
        println!("  Workspace : {}", config.dir.display());
        println!(
            "  Layout    : {}",
            match config.layout {
                StorageLayout::DotCph => "flat (.cph/*.prob, VS Code CPH compatible)",
                StorageLayout::Folder => "folder (<group>/<problem>/tests/)",
            }
        );
        println!("Press Ctrl+C to stop. (Tip: use --tui to run inside Zed's sidebar terminal!)");
    }

    if config.open_browser && !config.tui {
        let url = format!("http://{}:{}", config.host, config.port);
        thread::spawn(move || {
            open_gui_window(&url);
        });
    }

    if let Some(listener) = companion_listener {
        let st = Arc::clone(&state);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st_conn = Arc::clone(&st);
                thread::spawn(move || handle_connection(stream, st_conn, true));
            }
        });
    }

    if config.tui {
        let st_http = Arc::clone(&state);
        thread::spawn(move || {
            for stream in main_listener.incoming().flatten() {
                let st_conn = Arc::clone(&st_http);
                thread::spawn(move || handle_connection(stream, st_conn, false));
            }
        });
        if let Err(e) = tui::run_tui(state) {
            eprintln!("TUI error: {e}");
            std::process::exit(1);
        }
        return;
    }

    for stream in main_listener.incoming().flatten() {
        let st_conn = Arc::clone(&state);
        thread::spawn(move || handle_connection(stream, st_conn, false));
    }
}

fn handle_connection(
    mut stream: std::net::TcpStream,
    state: Arc<Mutex<AppState>>,
    companion_only: bool,
) {
    let req = match read_request(&mut stream) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(e) => {
            let _ = write_response(&mut stream, &HttpResponse::json_error(400, e));
            return;
        }
    };

    if req.method == "OPTIONS" {
        let _ = write_response(&mut stream, &HttpResponse::empty(204));
        return;
    }

    let resp = if companion_only {
        if req.method == "POST" {
            handle_companion_post(&req, &state)
        } else if req.method == "GET" && req.path == "/getSubmit" {
            handle_get_submit(&state)
        } else {
            HttpResponse::json(
                200,
                &serde_json::json!({
                    "service": "cph-companion",
                    "status": "listening"
                }),
            )
        }
    } else {
        route(&req, &state)
    };

    let _ = write_response(&mut stream, &resp);
}

fn route(req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let method = req.method.as_str();
    let path = req.path.as_str();

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => HttpResponse::html(UI_HTML),

        // Competitive Companion POST receiver (same port as VS Code CPH: 27121).
        ("POST", "/") | ("POST", "/problem") => handle_companion_post(req, state),

        // cph-submit browser extension polling endpoint.
        ("GET", "/getSubmit") => handle_get_submit(state),

        // GUI state & settings
        ("GET", "/api/state") => handle_get_state(state),
        ("POST", "/api/refresh") => {
            let mut st = state.lock().unwrap();
            st.reload_from_disk();
            drop(st);
            handle_get_state(state)
        }
        ("PUT", "/api/settings") => handle_put_settings(req, state),
        ("POST", "/api/problems/import") => handle_import_problem(req, state),
        ("POST", "/api/focus-file") => handle_focus_file(req, state),
        ("POST", "/api/submit/clear") => {
            let mut st = state.lock().unwrap();
            st.pending_submit = None;
            st.bump();
            HttpResponse::json(200, &serde_json::json!({ "ok": true }))
        }
        _ => {
            if let Some(rest) = path.strip_prefix("/api/problems/") {
                let mut segs = rest.splitn(2, '/');
                let id = segs.next().unwrap_or("");
                let sub = segs.next();
                match (method, sub) {
                    ("GET", None) => handle_get_problem(id, state),
                    ("DELETE", None) => handle_delete_problem(id, state),
                    ("PUT", Some("tests")) => handle_put_tests(id, req, state),
                    ("PUT", Some("checker")) => handle_put_checker(id, req, state),
                    ("POST", Some("run")) => handle_run_problem(id, req, state),
                    ("POST", Some("submit")) => handle_submit_problem(id, state),
                    ("POST", Some("open-editor")) => handle_open_editor(id, state),
                    _ => HttpResponse::json_error(404, "Endpoint not found"),
                }
            } else {
                HttpResponse::json_error(404, "Not found")
            }
        }
    }
}

fn handle_companion_post(req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body = match req.body_str() {
        Ok(b) => b,
        Err(e) => return HttpResponse::json_error(400, e),
    };
    let problem = match Problem::from_json(body) {
        Ok(p) => p,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid problem JSON: {e}")),
    };

    let (base_dir, lang, layout, auto_open, editor_cmd, quiet) = {
        let st = state.lock().unwrap();
        (
            st.config.dir.clone(),
            st.settings.default_language.clone(),
            st.config.layout,
            st.settings.auto_open_in_zed,
            st.settings.editor_command.clone(),
            st.config.tui,
        )
    };

    match save_incoming_problem(&base_dir, problem, &lang, layout) {
        Ok(stored) => {
            let id = stored.id.clone();
            let name = stored.problem.name.clone();
            let sol_file = stored.solution_file.to_string_lossy().to_string();
            let sol_path = stored.solution_file.clone();
            let mut st = state.lock().unwrap();
            st.problems.insert(id.clone(), stored);
            st.latest_problem_id = Some(id.clone());
            st.bump();
            if !quiet {
                println!("[received] {} -> {}", name, sol_file);
            }
            if auto_open {
                thread::spawn(move || {
                    let _ = launch_in_editor(&sol_path, &editor_cmd);
                });
            }
            HttpResponse::json(
                200,
                &serde_json::json!({
                    "ok": true,
                    "id": id,
                    "name": name,
                    "solutionFile": sol_file,
                }),
            )
        }
        Err(e) => HttpResponse::json_error(500, e),
    }
}

fn handle_import_problem(req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body_str = match req.body_str() {
        Ok(s) => s,
        Err(e) => return HttpResponse::json_error(400, e),
    };
    let body: ImportBody = match serde_json::from_str(body_str) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid request: {e}")),
    };
    let problem = match Problem::from_json(&body.json) {
        Ok(p) => p,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid problem JSON: {e}")),
    };

    let (base_dir, lang, layout) = {
        let st = state.lock().unwrap();
        let l = body
            .language
            .as_deref()
            .map(normalize_language)
            .unwrap_or(st.settings.default_language.as_str())
            .to_string();
        (st.config.dir.clone(), l, st.config.layout)
    };

    match save_incoming_problem(&base_dir, problem, &lang, layout) {
        Ok(stored) => {
            let id = stored.id.clone();
            let mut st = state.lock().unwrap();
            st.problems.insert(id.clone(), stored);
            st.latest_problem_id = Some(id.clone());
            st.bump();
            let detail = st.detail(&id);
            HttpResponse::json(
                201,
                &serde_json::json!({
                    "ok": true,
                    "id": id,
                    "problem": detail,
                }),
            )
        }
        Err(e) => HttpResponse::json_error(500, e),
    }
}

fn handle_get_submit(state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let mut st = state.lock().unwrap();
    if let Some(ref mut pending) = st.pending_submit {
        if !pending.picked_up {
            pending.picked_up = true;
            let resp = CphSubmitResponse::from_pending(pending);
            let name = pending.problem_name.clone();
            let quiet = st.config.tui;
            st.bump();
            if !quiet {
                println!("[submit] served {} to cph-submit extension", name);
            }
            return HttpResponse::json(200, &resp);
        }
    }
    HttpResponse::json(200, &CphSubmitResponse::empty())
}

fn handle_focus_file(req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body_str = match req.body_str() {
        Ok(s) => s,
        Err(e) => return HttpResponse::json_error(400, e),
    };
    let body: FocusFileBody = match serde_json::from_str(body_str) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid focus JSON: {e}")),
    };

    let target_path = PathBuf::from(body.file.trim());
    let target_canon = target_path.canonicalize().ok();
    let target_name = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());

    let mut st = state.lock().unwrap();
    // Try exact canonical path match first, then filename match.
    let mut matched = st.problems.values().find(|sp| {
        if let Some(ref tc) = target_canon {
            if let Ok(sc) = sp.solution_file.canonicalize() {
                return &sc == tc;
            }
        }
        sp.solution_file == target_path
    });
    if matched.is_none() {
        if let Some(ref tn) = target_name {
            matched = st.problems.values().find(|sp| {
                sp.solution_file
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase() == *tn)
            });
        }
    }

    if let Some(sp) = matched {
        let id = sp.id.clone();
        let name = sp.problem.name.clone();
        let quiet = st.config.tui;
        st.latest_problem_id = Some(id.clone());
        st.focus_seq = st.focus_seq.wrapping_add(1);
        st.bump();
        if !quiet {
            println!("[focus] {} ({})", name, body.file);
        }
        HttpResponse::json(
            200,
            &serde_json::json!({ "ok": true, "id": id, "name": name }),
        )
    } else {
        HttpResponse::json_error(404, format!("No CPH problem found for {}", body.file))
    }
}

fn send_focus_request(host: &str, port: u16, file: &str) -> Result<(), String> {
    let addr = format!("{host}:{port}");
    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("Could not reach cph-companion on {addr}: {e}"))?;
    let body = serde_json::json!({ "file": file }).to_string();
    let req = format!(
        "POST /api/focus-file HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("Failed sending focus request: {e}"))?;
    let _ = stream.flush();
    Ok(())
}

fn handle_get_state(state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let st = state.lock().unwrap();
    HttpResponse::json(
        200,
        &serde_json::json!({
            "version": st.version,
            "focusSeq": st.focus_seq,
            "host": st.config.host,
            "port": st.config.port,
            "companionPort": st.config.companion_port,
            "companionListening": st.companion_listening,
            "workspaceDir": st.config.dir.to_string_lossy(),
            "latestProblemId": st.latest_problem_id,
            "settings": st.settings,
            "problems": st.summaries(),
            "pendingSubmit": st.pending_submit,
        }),
    )
}

fn handle_get_problem(id: &str, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let st = state.lock().unwrap();
    match st.detail(id) {
        Some(detail) => HttpResponse::json(200, &detail),
        None => HttpResponse::json_error(404, "Problem not found"),
    }
}

fn handle_put_tests(id: &str, req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body_str = match req.body_str() {
        Ok(s) => s,
        Err(e) => return HttpResponse::json_error(400, e),
    };
    let body: UpdateTestsBody = match serde_json::from_str(body_str) {
        Ok(b) => b,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid tests JSON: {e}")),
    };

    let mut st = state.lock().unwrap();
    let Some(stored) = st.problems.get_mut(id) else {
        return HttpResponse::json_error(404, "Problem not found");
    };
    if let Err(e) = update_tests(stored, body.tests) {
        return HttpResponse::json_error(500, e);
    }
    st.bump();
    match st.detail(id) {
        Some(detail) => HttpResponse::json(200, &detail),
        None => HttpResponse::json_error(500, "Failed to read updated problem"),
    }
}

fn handle_put_checker(id: &str, req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body_str = match req.body_str() {
        Ok(s) => s,
        Err(e) => return HttpResponse::json_error(400, e),
    };
    let checker: CustomChecker = match serde_json::from_str(body_str) {
        Ok(c) => c,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid checker JSON: {e}")),
    };

    let mut st = state.lock().unwrap();
    let Some(stored) = st.problems.get_mut(id) else {
        return HttpResponse::json_error(404, "Problem not found");
    };
    if let Err(e) = update_checker(stored, checker) {
        return HttpResponse::json_error(500, e);
    }
    st.bump();
    match st.detail(id) {
        Some(detail) => HttpResponse::json(200, &detail),
        None => HttpResponse::json_error(500, "Failed to read updated problem"),
    }
}

fn handle_run_problem(id: &str, req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body: RunBody = req
        .body_str()
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let (stored, settings, indices) = {
        let st = state.lock().unwrap();
        let Some(stored) = st.problems.get(id).cloned() else {
            return HttpResponse::json_error(404, "Problem not found");
        };
        let indices = if let Some(idx) = body.test_index {
            Some(vec![idx])
        } else if body.only_failed.unwrap_or(false) {
            if let Some(prev) = st.last_runs.get(id) {
                let failed: Vec<usize> = prev
                    .results
                    .iter()
                    .filter(|r| r.verdict != model::Verdict::Ac)
                    .map(|r| r.index)
                    .collect();
                if failed.is_empty() {
                    None
                } else {
                    Some(failed)
                }
            } else {
                None
            }
        } else {
            None
        };
        (stored, st.settings.clone(), indices)
    };

    let is_partial = indices.is_some();
    let mut batch = runner::run_problem_tests(&stored, &settings, indices);

    let mut st = state.lock().unwrap();
    if is_partial {
        if let Some(prev) = st.last_runs.get(id).cloned() {
            let mut merged = prev.results;
            for r in batch.results {
                if let Some(existing) = merged.iter_mut().find(|x| x.index == r.index) {
                    *existing = r;
                } else {
                    merged.push(r);
                }
            }
            merged.retain(|r| r.index < stored.problem.tests.len());
            merged.sort_by_key(|r| r.index);
            batch.passed = merged
                .iter()
                .filter(|r| r.verdict == model::Verdict::Ac)
                .count();
            batch.total = stored.problem.tests.len();
            batch.results = merged;
        }
    }

    st.last_runs.insert(id.to_string(), batch.clone());
    st.bump();
    HttpResponse::json(200, &batch)
}

fn handle_submit_problem(id: &str, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let mut st = state.lock().unwrap();
    let Some(stored) = st.problems.get(id).cloned() else {
        return HttpResponse::json_error(404, "Problem not found");
    };

    let source_code = match std::fs::read_to_string(&stored.solution_file) {
        Ok(s) => s,
        Err(e) => {
            return HttpResponse::json_error(
                500,
                format!("Could not read solution file {}: {e}", stored.solution_file.display()),
            )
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

    st.pending_submit = Some(pending.clone());
    let quiet = st.config.tui;
    st.bump();
    if !quiet {
        println!(
            "[submit] queued {} (lang_id={}) on /getSubmit",
            pending.problem_name, pending.language_id
        );
    }
    HttpResponse::json(200, &pending)
}

pub(crate) fn launch_in_editor(solution_file: &Path, custom_cmd: &str) -> Result<String, String> {
    let custom_cmd = custom_cmd.trim();
    let candidates: Vec<String> = if !custom_cmd.is_empty() {
        vec![custom_cmd.to_string()]
    } else {
        vec!["zed".to_string(), "zeditor".to_string(), "code".to_string()]
    };

    // Jump straight into `void solve()` when supported by Zed CLI (`file:line:col`).
    let cursor_arg = storage::find_cursor_in_file(solution_file)
        .map(|(line, col)| format!("{}:{line}:{col}", solution_file.display()));

    for bin in candidates {
        let is_zed = bin == "zed" || bin == "zeditor" || bin.ends_with("/zed") || bin.ends_with("/zeditor");
        let mut cmd = Command::new(&bin);
        if is_zed {
            if let Some(ref target) = cursor_arg {
                cmd.arg(target);
            } else {
                cmd.arg(solution_file);
            }
        } else {
            cmd.arg(solution_file);
        }
        let status = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if status.is_ok() {
            return Ok(bin);
        }
    }

    Err(format!(
        "Could not launch Zed CLI. Open {}",
        solution_file.display()
    ))
}

fn handle_open_editor(id: &str, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let (solution_file, custom_cmd) = {
        let st = state.lock().unwrap();
        let Some(stored) = st.problems.get(id) else {
            return HttpResponse::json_error(404, "Problem not found");
        };
        (
            stored.solution_file.clone(),
            st.settings.editor_command.clone(),
        )
    };

    match launch_in_editor(&solution_file, &custom_cmd) {
        Ok(bin) => HttpResponse::json(
            200,
            &serde_json::json!({
                "ok": true,
                "editor": bin,
                "file": solution_file.to_string_lossy()
            }),
        ),
        Err(e) => HttpResponse::json_error(404, e),
    }
}

fn handle_delete_problem(id: &str, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let mut st = state.lock().unwrap();
    let Some(stored) = st.problems.remove(id) else {
        return HttpResponse::json_error(404, "Problem not found");
    };
    st.last_runs.remove(id);
    if st.latest_problem_id.as_deref() == Some(id) {
        st.latest_problem_id = st.problems.keys().next().cloned();
    }
    let base_dir = st.config.dir.clone();
    match delete_stored_problem(&base_dir, &stored) {
        Ok(message) => {
            st.bump();
            HttpResponse::json(
                200,
                &serde_json::json!({
                    "ok": true,
                    "message": message,
                    "nextId": st.latest_problem_id,
                }),
            )
        }
        Err(e) => {
            st.problems.insert(id.to_string(), stored);
            HttpResponse::json_error(500, e)
        }
    }
}

fn handle_put_settings(req: &HttpRequest, state: &Arc<Mutex<AppState>>) -> HttpResponse {
    let body_str = match req.body_str() {
        Ok(s) => s,
        Err(e) => return HttpResponse::json_error(400, e),
    };
    let mut new_settings: Settings = match serde_json::from_str(body_str) {
        Ok(s) => s,
        Err(e) => return HttpResponse::json_error(400, format!("Invalid settings JSON: {e}")),
    };
    new_settings.default_language = normalize_language(&new_settings.default_language).to_string();

    let mut st = state.lock().unwrap();
    if let Err(e) = save_settings(&st.config.dir, &new_settings) {
        return HttpResponse::json_error(500, e);
    }
    st.settings = new_settings.clone();
    st.bump();
    HttpResponse::json(200, &new_settings)
}

fn configure_detached(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

fn is_server_reachable(host: &str, port: u16) -> bool {
    let addr = format!("{host}:{port}");
    match addr.parse() {
        Ok(sock) => TcpStream::connect_timeout(&sock, Duration::from_millis(200)).is_ok(),
        Err(_) => TcpStream::connect(&addr).is_ok(),
    }
}

fn launch_gui_detached(config: &Config, cli_lang: Option<&str>) -> Result<(), String> {
    if !is_server_reachable(&config.host, config.port) {
        let exe = std::env::current_exe()
            .map_err(|e| format!("Could not determine cph-companion executable path: {e}"))?;
        let mut cmd = Command::new(exe);
        cmd.arg("--host")
            .arg(&config.host)
            .arg("--port")
            .arg(config.port.to_string())
            .arg("--companion-port")
            .arg(config.companion_port.to_string())
            .arg("--dir")
            .arg(&config.dir)
            .arg("--layout")
            .arg(match config.layout {
                StorageLayout::DotCph => "cph",
                StorageLayout::Folder => "folder",
            });
        if let Some(lang) = cli_lang {
            cmd.arg("--language").arg(lang);
        }
        configure_detached(&mut cmd)
            .spawn()
            .map_err(|e| format!("Failed to start detached cph-companion server: {e}"))?;

        for _ in 0..60 {
            if is_server_reachable(&config.host, config.port) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    let url = format!("http://{}:{}", config.host, config.port);
    open_gui_window(&url);
    Ok(())
}

pub(crate) fn open_gui_window(url: &str) {
    // Prefer a slim standalone app window when Chromium/Chrome is available.
    // Detach and silence stdio so the window survives terminal exit and never pollutes Zed's terminal.
    let app_arg = format!("--app={url}");
    let size_arg = "--window-size=400,820";
    for browser in ["google-chrome", "chromium", "chromium-browser", "brave"] {
        let mut cmd = Command::new(browser);
        cmd.arg(&app_arg).arg(size_arg);
        if configure_detached(&mut cmd).spawn().is_ok() {
            return;
        }
    }
    let mut cmd = Command::new("xdg-open");
    cmd.arg(url);
    let _ = configure_detached(&mut cmd).spawn();
}

fn parse_args() -> (Config, Option<String>, Option<String>, bool) {
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 27121;
    let mut companion_port: u16 = 10045;
    let mut dir = PathBuf::from(".");
    let mut layout = StorageLayout::DotCph;
    let mut open_browser = false;
    let mut tui = false;
    let mut gui_only = false;
    let mut cli_lang: Option<String> = None;
    let mut focus_file: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--port" => {
                if let Some(v) = args.next() {
                    port = v.parse().unwrap_or(27121);
                }
            }
            "--companion-port" => {
                if let Some(v) = args.next() {
                    companion_port = v.parse().unwrap_or(10045);
                }
            }
            "-d" | "--dir" => {
                if let Some(v) = args.next() {
                    dir = PathBuf::from(v);
                }
            }
            "--layout" => {
                if let Some(v) = args.next() {
                    layout = match v.to_ascii_lowercase().as_str() {
                        "folder" | "nested" => StorageLayout::Folder,
                        _ => StorageLayout::DotCph,
                    };
                }
            }
            "-l" | "--language" => {
                if let Some(v) = args.next() {
                    cli_lang = Some(v);
                }
            }
            "--focus" => {
                if let Some(v) = args.next() {
                    focus_file = Some(v);
                }
            }
            "--host" => {
                if let Some(v) = args.next() {
                    host = v;
                }
            }
            "--tui" => {
                tui = true;
            }
            "--gui" => {
                gui_only = true;
            }
            "--open" => {
                open_browser = true;
            }
            "-h" | "--help" => {
                println!(
                    "cph-companion - CPH sidebar TUI, web GUI, runner, Competitive Companion & cph-submit server for Zed\n\n\
                     USAGE:\n  cph-companion [OPTIONS]\n\n\
                     OPTIONS:\n\
                       -t, --tui                    Run interactive TUI inside Zed's sidebar terminal\n\
                           --gui                    Open the web GUI popup window in detached mode (starts server detached if needed)\n\
                           --focus <FILE>           Tell running cph-companion to show testcases for FILE\n\
                       -p, --port <PORT>            GUI, API, cph-submit & companion port [default: 27121]\n\
                           --companion-port <PORT>  Extra Competitive Companion port (0 to disable) [default: 10045]\n\
                       -d, --dir <DIR>              Workspace directory [default: . (current directory)]\n\
                           --layout <MODE>          cph (flat .cph/*.prob) or folder [default: cph]\n\
                       -l, --language <LANG>        Default language: cpp, python, rust, java\n\
                           --host <HOST>            Bind address [default: 127.0.0.1]\n\
                           --open                   Open web GUI in a slim browser app window\n\
                       -h, --help                   Show this help"
                );
                std::process::exit(0);
            }
            "-t" => {
                tui = true;
            }
            other => {
                eprintln!("Unknown argument: {other} (use --help for options)");
            }
        }
    }

    (
        Config {
            host,
            port,
            companion_port,
            dir,
            layout,
            open_browser,
            tui,
        },
        cli_lang,
        focus_file,
        gui_only,
    )
}
