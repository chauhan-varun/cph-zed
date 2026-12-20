//! Filesystem storage supporting both:
//! - Flat VS Code CPH layout (`.cph/.<filename>_<hash>.prob` + `<filename>` right in workspace root) [default]
//! - Nested folder layout (`<group>/<name>/problem.json` + `tests/*.in|out`) [legacy]

use crate::model::{now_ms, sanitize_filename, CustomChecker, Problem, Settings, TestCase};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const CPP_TEMPLATE: &str = r#"// Problem: {{name}}
// Contest: {{group}}
// URL: {{url}}
// Time Limit: {{time_limit}}
// Memory Limit: {{memory_limit}} MB

#include <bits/stdc++.h>
using namespace std;

#ifdef LOCAL
#define debug(x) cerr << #x << " = " << (x) << endl
#else
#define debug(x)
#endif

using ll = long long;
using pii = pair<int, int>;
using vi = vector<int>;

void solve() {
    // TODO: Implement solution
}

int main() {
    ios::sync_with_stdio(false);
    cin.tie(nullptr);

    int t = 1;
    // cin >> t;  // Uncomment for multiple test cases
    while (t--) {
        solve();
    }

    return 0;
}
"#;

pub const PYTHON_TEMPLATE: &str = r#"# Problem: {{name}}
# Contest: {{group}}
# URL: {{url}}
# Time Limit: {{time_limit}}
# Memory Limit: {{memory_limit}} MB

import sys
from collections import defaultdict, deque
from math import gcd, lcm, sqrt, ceil, floor
from heapq import heappush, heappop
from bisect import bisect_left, bisect_right

input = sys.stdin.readline

def solve():
    # TODO: Implement solution
    pass

def main():
    t = 1
    # t = int(input())  # Uncomment for multiple test cases
    for _ in range(t):
        solve()

if __name__ == "__main__":
    main()
"#;

pub const RUST_TEMPLATE: &str = r#"// Problem: {{name}}
// Contest: {{group}}
// URL: {{url}}
// Time Limit: {{time_limit}}
// Memory Limit: {{memory_limit}} MB

use std::io::{self, Read};

fn solve(input: &str) {
    let mut _it = input.split_whitespace();
    // TODO: Implement solution
}

fn main() {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input).unwrap();
    solve(&input);
}
"#;

pub const JAVA_TEMPLATE: &str = r#"// Problem: {{name}}
// Contest: {{group}}
// URL: {{url}}
// Time Limit: {{time_limit}}
// Memory Limit: {{memory_limit}} MB

import java.io.*;
import java.util.*;

public class Main {
    public static void main(String[] args) throws Exception {
        BufferedReader br = new BufferedReader(new InputStreamReader(System.in));
        StringBuilder out = new StringBuilder();
        // TODO: Implement solution
        System.out.print(out.toString());
    }
}
"#;

pub fn normalize_language(lang: &str) -> &'static str {
    match lang.trim().to_ascii_lowercase().as_str() {
        "python" | "py" | "python3" => "python",
        "rust" | "rs" => "rust",
        "java" => "java",
        _ => "cpp",
    }
}

pub fn extension_for_language(lang: &str) -> &'static str {
    match normalize_language(lang) {
        "python" => "py",
        "rust" => "rs",
        "java" => "java",
        _ => "cpp",
    }
}

pub fn language_from_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "py" => "python",
        "rs" => "rust",
        "java" => "java",
        _ => "cpp",
    }
}

pub fn generate_solution(problem: &Problem, language: &str) -> String {
    let (content, _cursor) = generate_solution_with_cursor(problem, language);
    content
}

/// Generate solution file content and optional 1-indexed `(line, col)` cursor position.
/// For C++, prefers the user's Zed snippet at `~/.config/zed/snippets/c++.json` and places the
/// cursor at `$0` (inside `void solve()`).
pub fn generate_solution_with_cursor(
    problem: &Problem,
    language: &str,
) -> (String, Option<(usize, usize)>) {
    if normalize_language(language) == "cpp" {
        if let Some((content, cursor)) = load_zed_cpp_snippet(problem) {
            return (content, cursor);
        }
    }

    let template = match normalize_language(language) {
        "python" => PYTHON_TEMPLATE,
        "rust" => RUST_TEMPLATE,
        "java" => JAVA_TEMPLATE,
        _ => CPP_TEMPLATE,
    };

    let content = template
        .replace("{{name}}", &problem.name)
        .replace("{{group}}", &problem.group)
        .replace("{{url}}", &problem.url)
        .replace("{{time_limit}}", &problem.time_limit_str())
        .replace("{{memory_limit}}", &problem.memory_limit.to_string());
    let cursor = find_cursor_in_text(&content);
    (content, cursor)
}

fn zed_cpp_snippet_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/zed/snippets/c++.json"))
}

fn load_zed_cpp_snippet(problem: &Problem) -> Option<(String, Option<(usize, usize)>)> {
    let path = zed_cpp_snippet_path()?;
    let raw = fs::read_to_string(path).ok()?;
    parse_zed_snippet_json(&raw, problem)
}

fn parse_zed_snippet_json(
    raw: &str,
    problem: &Problem,
) -> Option<(String, Option<(usize, usize)>)> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;

    let entry = obj
        .get("Competitive Programming Template")
        .or_else(|| obj.values().find(|v| v.get("body").is_some()))?;
    let body_arr = entry.get("body")?.as_array()?;

    let mut lines: Vec<String> = Vec::with_capacity(body_arr.len());
    let mut cursor: Option<(usize, usize)> = None;

    for (idx, item) in body_arr.iter().enumerate() {
        let mut line = item.as_str()?.to_string();

        if let Some(pos) = line.find("$0") {
            let col = line[..pos].chars().count() + 1;
            cursor = Some((idx + 1, col));
            line.replace_range(pos..pos + 2, "");
        }

        // Adapt `cin >> t;` automatically when Competitive Companion reports a single-test problem.
        if matches!(problem.test_type, crate::model::TestType::Single)
            && line.trim_start().starts_with("cin >> t;")
        {
            let indent = &line[..line.len() - line.trim_start().len()];
            line = format!("{indent}// cin >> t;  // single-test problem");
        }

        lines.push(line);
    }

    let mut content = lines.join("\n");
    content.push('\n');
    if cursor.is_none() {
        cursor = find_cursor_in_text(&content);
    }
    Some((content, cursor))
}

/// Find the 1-indexed `(line, col)` inside `void solve()` for jumping straight to the solution body.
pub fn find_cursor_in_file(path: &Path) -> Option<(usize, usize)> {
    let text = fs::read_to_string(path).ok()?;
    find_cursor_in_text(&text)
}

fn find_cursor_in_text(text: &str) -> Option<(usize, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("void solve(") && trimmed.contains('{') {
            if let Some(next_line) = lines.get(idx + 1) {
                if next_line.trim() == "}" {
                    return Some((idx + 1, line.len() + 1));
                }
                let col = next_line.chars().count() + 1;
                return Some((idx + 2, col.max(1)));
            }
            return Some((idx + 1, 1));
        }
        if trimmed.starts_with("def solve(") {
            return Some((idx + 2, 5));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageLayout {
    /// Flat VS Code CPH layout: `<dir>/<problem>.<ext>` + `<dir>/.cph/.<filename>_<hash>.prob`
    DotCph,
    /// Legacy nested layout: `<dir>/<group>/<problem>/problem.json` + `tests/*.in|out`
    Folder,
}

#[derive(Debug, Clone)]
pub enum StorageOrigin {
    /// Metadata lives in a `.cph/*.prob` file.
    DotCph { prob_file: PathBuf },
    /// Metadata lives in `<dir>/problem.json` with `tests/*.in|out`.
    Folder,
}

#[derive(Debug, Clone)]
pub struct StoredProblem {
    pub id: String,
    pub dir: PathBuf,
    pub solution_file: PathBuf,
    pub language: String,
    pub problem: Problem,
    pub updated_at_ms: u64,
    pub origin: StorageOrigin,
}

impl StoredProblem {
    pub fn storage_mode(&self) -> &'static str {
        match self.origin {
            StorageOrigin::DotCph { .. } => "cph",
            StorageOrigin::Folder => "folder",
        }
    }
}

fn settings_path(base_dir: &Path) -> PathBuf {
    let cph_dir = base_dir.join(".cph");
    if cph_dir.is_dir() {
        let candidate = cph_dir.join("cph-companion-settings.json");
        if candidate.is_file() || !base_dir.join(".cph-settings.json").is_file() {
            return candidate;
        }
    }
    base_dir.join(".cph-settings.json")
}

pub fn load_settings(base_dir: &Path, fallback_lang: Option<&str>) -> Settings {
    let path = settings_path(base_dir);
    let mut settings = if let Ok(data) = fs::read_to_string(&path) {
        serde_json::from_str::<Settings>(&data).unwrap_or_default()
    } else if let Ok(data) = fs::read_to_string(base_dir.join(".cph-settings.json")) {
        serde_json::from_str::<Settings>(&data).unwrap_or_default()
    } else {
        Settings::default()
    };

    if let Some(lang) = fallback_lang {
        settings.default_language = normalize_language(lang).to_string();
    } else {
        settings.default_language = normalize_language(&settings.default_language).to_string();
    }
    settings
}

pub fn save_settings(base_dir: &Path, settings: &Settings) -> Result<(), String> {
    fs::create_dir_all(base_dir).map_err(|e| format!("Failed to create dir: {e}"))?;
    let path = settings_path(base_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed to serialize settings: {e}"))?;
    fs::write(path, json).map_err(|e| format!("Failed to write settings: {e}"))
}

fn fnv1a_hex(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Deterministic URL-safe ID for a `.cph/*.prob` file.
pub fn problem_id_for_prob_file(prob_file: &Path, name: &str) -> String {
    let stem = sanitize_filename(name);
    let hash = fnv1a_hex(&prob_file.to_string_lossy());
    format!("{stem}__{}", &hash[..8])
}

/// Deterministic URL-safe ID for a legacy folder problem.
pub fn problem_id_for_folder(problem: &Problem) -> String {
    format!("{}__{}", problem.safe_group(), problem.safe_name())
}

/// Ensure a path stays strictly inside `base_dir` to prevent path traversal.
pub fn ensure_within_dir(base_dir: &Path, candidate: &Path) -> Result<PathBuf, String> {
    let base_canon = base_dir
        .canonicalize()
        .map_err(|e| format!("Invalid workspace dir: {e}"))?;
    let cand_canon = candidate
        .canonicalize()
        .map_err(|e| format!("Invalid path: {e}"))?;

    if cand_canon.starts_with(&base_canon) && cand_canon != base_canon {
        Ok(cand_canon)
    } else {
        Err("Path escapes workspace directory".to_string())
    }
}

/// Save an incoming problem (from Competitive Companion or JSON import).
/// Never overwrites an existing solution file!
pub fn save_incoming_problem(
    base_dir: &Path,
    mut problem: Problem,
    language: &str,
    layout: StorageLayout,
) -> Result<StoredProblem, String> {
    fs::create_dir_all(base_dir).map_err(|e| format!("Failed to create workspace dir: {e}"))?;

    if problem.name.trim().is_empty() {
        problem.name = "Untitled Problem".to_string();
    }
    if problem.group.trim().is_empty() {
        problem.group = "Local".to_string();
    }

    match layout {
        StorageLayout::DotCph => save_incoming_dot_cph(base_dir, problem, language),
        StorageLayout::Folder => save_incoming_folder(base_dir, problem, language),
    }
}

fn save_incoming_dot_cph(
    base_dir: &Path,
    mut problem: Problem,
    language: &str,
) -> Result<StoredProblem, String> {
    let cph_dir = base_dir.join(".cph");
    fs::create_dir_all(&cph_dir).map_err(|e| format!("Failed to create .cph dir: {e}"))?;

    let base_canon = base_dir
        .canonicalize()
        .unwrap_or_else(|_| base_dir.to_path_buf());

    // 1. Reuse existing `.cph/*.prob` matching the same URL (or same name+group).
    let existing = find_matching_dot_cph(&cph_dir, &problem);

    let safe_name = problem.safe_name();
    let lang = normalize_language(language);
    let ext = extension_for_language(lang);

    let (solution_file, prob_file) = if let Some((old_prob_path, old_prob)) = existing {
        // Preserve custom checker if incoming doesn't specify one.
        if !problem.custom_checker.enabled && problem.custom_checker.command.is_empty() {
            problem.custom_checker = old_prob.custom_checker;
        }
        let sol = old_prob
            .src_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .or_else(|| find_flat_solution_file(&base_canon, &safe_name, ext))
            .unwrap_or_else(|| base_canon.join(format!("{safe_name}.{ext}")));
        (sol, old_prob_path)
    } else {
        // Reuse an already-existing solution file right in `base_dir` (e.g., C_MEX_and_XOR.cpp).
        let sol = find_flat_solution_file(&base_canon, &safe_name, ext)
            .unwrap_or_else(|| base_canon.join(format!("{safe_name}.{ext}")));
        let file_name = sol
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("solution.cpp");
        let hash = fnv1a_hex(&sol.to_string_lossy());
        let prob_path = cph_dir.join(format!(".{file_name}_{hash}.prob"));
        (sol, prob_path)
    };

    if !solution_file.exists() {
        let content = generate_solution(&problem, lang);
        fs::write(&solution_file, content)
            .map_err(|e| format!("Failed to write solution file: {e}"))?;
    }

    let abs_sol = solution_file
        .canonicalize()
        .unwrap_or_else(|_| solution_file.clone());
    problem.src_path = Some(abs_sol.to_string_lossy().to_string());

    // Ensure every test case gets a stable id (VS Code CPH convention).
    let base_id = now_ms();
    for (i, tc) in problem.tests.iter_mut().enumerate() {
        if tc.id.is_none() {
            tc.id = Some(base_id + i as u64);
        }
    }

    write_prob_file(&prob_file, &problem)?;

    let detected_lang = language_from_path(&abs_sol).to_string();
    Ok(StoredProblem {
        id: problem_id_for_prob_file(&prob_file, &problem.name),
        dir: base_canon,
        solution_file: abs_sol,
        language: detected_lang,
        problem,
        updated_at_ms: now_ms(),
        origin: StorageOrigin::DotCph { prob_file },
    })
}

fn find_matching_dot_cph(cph_dir: &Path, incoming: &Problem) -> Option<(PathBuf, Problem)> {
    let entries = fs::read_dir(cph_dir).ok()?;
    let target_url = incoming.url.trim().trim_end_matches('/');
    let mut name_match: Option<(PathBuf, Problem)> = None;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("prob") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(p) = Problem::from_json(&raw) else {
            continue;
        };
        let p_url = p.url.trim().trim_end_matches('/');
        if !target_url.is_empty() && !p_url.is_empty() && p_url == target_url {
            return Some((path, p));
        }
        if name_match.is_none()
            && !incoming.name.trim().is_empty()
            && p.name.eq_ignore_ascii_case(&incoming.name)
            && p.group.eq_ignore_ascii_case(&incoming.group)
        {
            name_match = Some((path, p));
        }
    }
    name_match
}

fn find_flat_solution_file(base_dir: &Path, safe_name: &str, preferred_ext: &str) -> Option<PathBuf> {
    let direct = base_dir.join(format!("{safe_name}.{preferred_ext}"));
    if direct.is_file() {
        return Some(direct);
    }
    for ext in ["cpp", "cc", "cxx", "py", "rs", "java"] {
        let c = base_dir.join(format!("{safe_name}.{ext}"));
        if c.is_file() {
            return Some(c);
        }
    }

    // Match existing files ignoring case / punctuation differences (e.g. `D_1_Add_and_Protect` vs `D1_Add_and_Protect`).
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(|c| c.to_lowercase())
            .collect()
    };
    let target = norm(safe_name);
    if target.is_empty() {
        return None;
    }

    let entries = fs::read_dir(base_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "cpp" | "cc" | "cxx" | "py" | "rs" | "java") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if norm(stem) == target {
            return Some(path);
        }
    }
    None
}

fn save_incoming_folder(
    base_dir: &Path,
    mut problem: Problem,
    language: &str,
) -> Result<StoredProblem, String> {
    let safe_group = problem.safe_group();
    let safe_name = problem.safe_name();
    let lang = normalize_language(language);
    let ext = extension_for_language(lang);

    let dir = base_dir.join(&safe_group).join(&safe_name);
    let tests_dir = dir.join("tests");
    fs::create_dir_all(&tests_dir).map_err(|e| format!("Failed to create problem dir: {e}"))?;

    let solution_file = find_solution_file(&dir, &safe_name).unwrap_or_else(|| {
        if lang == "java" {
            dir.join("Main.java")
        } else {
            dir.join(format!("{safe_name}.{ext}"))
        }
    });

    if !solution_file.exists() {
        let content = generate_solution(&problem, lang);
        fs::write(&solution_file, content)
            .map_err(|e| format!("Failed to write solution file: {e}"))?;
    }

    let meta_path = dir.join("problem.json");
    if meta_path.exists()
        && !problem.custom_checker.enabled
        && problem.custom_checker.command.is_empty()
    {
        if let Ok(old_raw) = fs::read_to_string(&meta_path) {
            if let Ok(old_problem) = serde_json::from_str::<Problem>(&old_raw) {
                problem.custom_checker = old_problem.custom_checker;
            }
        }
    }

    write_problem_metadata_and_tests(&dir, &problem)?;

    let detected_lang = language_from_path(&solution_file).to_string();
    Ok(StoredProblem {
        id: problem_id_for_folder(&problem),
        dir,
        solution_file,
        language: detected_lang,
        problem,
        updated_at_ms: now_ms(),
        origin: StorageOrigin::Folder,
    })
}

fn write_prob_file(prob_file: &Path, problem: &Problem) -> Result<(), String> {
    if let Some(parent) = prob_file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create .cph dir: {e}"))?;
    }
    let json = serde_json::to_string(problem)
        .map_err(|e| format!("Failed to serialize .prob file: {e}"))?;
    fs::write(prob_file, json).map_err(|e| format!("Failed to write .prob file: {e}"))
}

/// Write `problem.json` and sync `tests/1.in`, `tests/1.out`, ... deleting stale numbered files.
pub fn write_problem_metadata_and_tests(dir: &Path, problem: &Problem) -> Result<(), String> {
    let tests_dir = dir.join("tests");
    fs::create_dir_all(&tests_dir).map_err(|e| format!("Failed to create tests dir: {e}"))?;

    if let Ok(entries) = fs::read_dir(&tests_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
                continue;
            };
            if ext != "in" && ext != "out" {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Ok(idx) = stem.parse::<usize>() {
                    if idx == 0 || idx > problem.tests.len() {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
    }

    for (i, tc) in problem.tests.iter().enumerate() {
        let num = i + 1;
        fs::write(tests_dir.join(format!("{num}.in")), &tc.input)
            .map_err(|e| format!("Failed to write test input {num}: {e}"))?;
        fs::write(tests_dir.join(format!("{num}.out")), &tc.output)
            .map_err(|e| format!("Failed to write test output {num}: {e}"))?;
    }

    let json = serde_json::to_string_pretty(problem)
        .map_err(|e| format!("Failed to serialize problem metadata: {e}"))?;
    fs::write(dir.join("problem.json"), json)
        .map_err(|e| format!("Failed to write problem.json: {e}"))?;

    Ok(())
}

pub fn update_tests(stored: &mut StoredProblem, mut tests: Vec<TestCase>) -> Result<(), String> {
    let base_id = now_ms();
    for (i, tc) in tests.iter_mut().enumerate() {
        if tc.id.is_none() {
            tc.id = Some(base_id + i as u64);
        }
    }
    stored.problem.tests = tests;
    match &stored.origin {
        StorageOrigin::DotCph { prob_file } => write_prob_file(prob_file, &stored.problem)?,
        StorageOrigin::Folder => write_problem_metadata_and_tests(&stored.dir, &stored.problem)?,
    }
    stored.updated_at_ms = now_ms();
    Ok(())
}

pub fn update_checker(
    stored: &mut StoredProblem,
    checker: CustomChecker,
) -> Result<(), String> {
    stored.problem.custom_checker = checker;
    match &stored.origin {
        StorageOrigin::DotCph { prob_file } => write_prob_file(prob_file, &stored.problem)?,
        StorageOrigin::Folder => write_problem_metadata_and_tests(&stored.dir, &stored.problem)?,
    }
    stored.updated_at_ms = now_ms();
    Ok(())
}

/// Delete a problem:
/// - In `.cph` mode: removes the `.prob` metadata file (keeps your `.cpp`/`.py` source safe!).
/// - In folder mode: deletes the problem subfolder (and empty group parent).
pub fn delete_stored_problem(base_dir: &Path, stored: &StoredProblem) -> Result<&'static str, String> {
    match &stored.origin {
        StorageOrigin::DotCph { prob_file } => {
            let safe_file = ensure_within_dir(base_dir, prob_file)?;
            fs::remove_file(&safe_file)
                .map_err(|e| format!("Failed to remove .prob file: {e}"))?;
            Ok("Removed from CPH (source file kept)")
        }
        StorageOrigin::Folder => {
            let safe_dir = ensure_within_dir(base_dir, &stored.dir)?;
            let parent = safe_dir.parent().map(Path::to_path_buf);
            fs::remove_dir_all(&safe_dir)
                .map_err(|e| format!("Failed to delete problem dir: {e}"))?;

            if let Some(group_dir) = parent {
                if let Ok(base_canon) = base_dir.canonicalize() {
                    if group_dir != base_canon && group_dir.starts_with(&base_canon) {
                        let is_empty = fs::read_dir(&group_dir)
                            .map(|mut it| it.next().is_none())
                            .unwrap_or(false);
                        if is_empty {
                            let _ = fs::remove_dir(&group_dir);
                        }
                    }
                }
            }
            Ok("Problem folder deleted")
        }
    }
}

/// Find the solution file inside a nested problem directory.
fn find_solution_file(dir: &Path, safe_name: &str) -> Option<PathBuf> {
    for ext in ["cpp", "cc", "cxx", "py", "rs", "java"] {
        let candidate = dir.join(format!("{safe_name}.{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let java_main = dir.join("Main.java");
    if java_main.is_file() {
        return Some(java_main);
    }

    let entries = fs::read_dir(dir).ok()?;
    let mut fallback: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "cpp" | "cc" | "cxx" | "py" | "rs" | "java") {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with("checker") {
                continue;
            }
            if fallback.is_none() {
                fallback = Some(path);
            }
        }
    }
    fallback
}

/// Discover BOTH:
/// 1. VS Code CPH `.cph/*.prob` files right inside `base_dir`
/// 2. Legacy `problem.json` folders under `base_dir` (and `base_dir/problems`)
pub fn scan_problems(base_dir: &Path, default_language: &str) -> Vec<StoredProblem> {
    let mut results = Vec::new();
    if !base_dir.exists() {
        return results;
    }

    // 1. Scan `.cph/*.prob`
    let cph_dir = base_dir.join(".cph");
    if cph_dir.is_dir() {
        scan_dot_cph_dir(base_dir, &cph_dir, default_language, &mut results);
    }

    // 2. Scan legacy folder-based `problem.json`
    scan_recursive(base_dir, 0, default_language, &mut results);

    results.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    results
}

fn scan_dot_cph_dir(
    base_dir: &Path,
    cph_dir: &Path,
    default_language: &str,
    out: &mut Vec<StoredProblem>,
) {
    let Ok(entries) = fs::read_dir(cph_dir) else {
        return;
    };
    let ext = extension_for_language(default_language);

    for entry in entries.flatten() {
        let prob_file = entry.path();
        if !prob_file.is_file() {
            continue;
        }
        if prob_file.extension().and_then(|s| s.to_str()) != Some("prob") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&prob_file) else {
            continue;
        };
        let Ok(problem) = Problem::from_json(&raw) else {
            continue;
        };

        let solution_file = problem
            .src_path
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| find_flat_solution_file(base_dir, &problem.safe_name(), ext))
            .or_else(|| problem.src_path.as_deref().map(PathBuf::from))
            .unwrap_or_else(|| base_dir.join(format!("{}.{ext}", problem.safe_name())));

        let dir = solution_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| base_dir.to_path_buf());
        let language = language_from_path(&solution_file).to_string();
        let updated_at_ms = fs::metadata(&prob_file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        out.push(StoredProblem {
            id: problem_id_for_prob_file(&prob_file, &problem.name),
            dir,
            solution_file,
            language,
            problem,
            updated_at_ms,
            origin: StorageOrigin::DotCph { prob_file },
        });
    }
}

fn scan_recursive(dir: &Path, depth: usize, default_language: &str, out: &mut Vec<StoredProblem>) {
    if depth > 4 {
        return;
    }

    let meta_path = dir.join("problem.json");
    if meta_path.is_file() {
        if let Ok(raw) = fs::read_to_string(&meta_path) {
            if let Ok(mut problem) = Problem::from_json(&raw) {
                sync_tests_from_disk(dir, &mut problem);

                let safe_name = problem.safe_name();
                let ext = extension_for_language(default_language);
                let solution_file = find_solution_file(dir, &safe_name)
                    .unwrap_or_else(|| dir.join(format!("{safe_name}.{ext}")));
                let language = language_from_path(&solution_file).to_string();
                let updated_at_ms = fs::metadata(&meta_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);

                out.push(StoredProblem {
                    id: problem_id_for_folder(&problem),
                    dir: dir.to_path_buf(),
                    solution_file,
                    language,
                    problem,
                    updated_at_ms,
                    origin: StorageOrigin::Folder,
                });
            }
        }
        return;
    }

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(Component::Normal(name)) = path.components().last() {
                let name = name.to_string_lossy();
                if name.starts_with('.') || name == "tests" {
                    continue;
                }
            }
            scan_recursive(&path, depth + 1, default_language, out);
        }
    }
}

fn sync_tests_from_disk(dir: &Path, problem: &mut Problem) {
    let tests_dir = dir.join("tests");
    if !tests_dir.is_dir() {
        return;
    }
    for (i, tc) in problem.tests.iter_mut().enumerate() {
        let num = i + 1;
        let in_path = tests_dir.join(format!("{num}.in"));
        let out_path = tests_dir.join(format!("{num}.out"));
        if let Ok(s) = fs::read_to_string(&in_path) {
            tc.input = s;
        }
        if let Ok(s) = fs::read_to_string(&out_path) {
            tc.output = s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_and_submit_url() {
        let p = Problem {
            name: "D1. Add and Protect (easy version)".into(),
            group: "Codeforces - Round 999 (Div. 2)".into(),
            url: "https://codeforces.com/contest/2000/problem/D1".into(),
            ..Default::default()
        };
        assert_eq!(p.safe_name(), "D1_Add_and_Protect_easy_version");
        assert_eq!(p.safe_group(), "Codeforces_-_Round_999_Div_2");
        assert_eq!(p.submit_url(), "https://codeforces.com/contest/2000/submit");
    }

    #[test]
    fn test_templates_distinct() {
        let p = Problem {
            name: "A. Demo".into(),
            group: "Contest".into(),
            url: "https://example.com".into(),
            memory_limit: 256,
            time_limit: 1500,
            ..Default::default()
        };
        assert!(generate_solution(&p, "cpp").contains("#include <bits/stdc++.h>"));
        assert!(generate_solution(&p, "python").contains("def solve():"));
        assert!(generate_solution(&p, "rust").contains("fn solve("));
        assert!(generate_solution(&p, "java").contains("public class Main"));
    }

    #[test]
    fn test_zed_snippet_cursor_and_single_test() {
        let snippet = r##"{
            "Competitive Programming Template": {
                "prefix": "xxx",
                "body": [
                    "#include <bits/stdc++.h>",
                    "void solve() {",
                    "  $0",
                    "}",
                    "int32_t main() {",
                    "  cin >> t;  // comment out",
                    "}"
                ]
            }
        }"##;
        let p = Problem {
            test_type: crate::model::TestType::Single,
            ..Default::default()
        };
        let (code, cursor) = parse_zed_snippet_json(snippet, &p).unwrap();
        assert!(!code.contains("$0"));
        assert!(code.contains("// cin >> t;"));
        assert_eq!(cursor, Some((3, 3)));
    }

    #[test]
    fn test_dot_cph_reuses_existing_source() {
        let tmp = std::env::temp_dir().join(format!("cph_dot_test_{}", now_ms()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let existing_cpp = tmp.join("C_MEX_and_XOR.cpp");
        fs::write(&existing_cpp, "// my existing solution\n").unwrap();

        let p = Problem {
            name: "C. MEX and XOR".into(),
            group: "Codeforces - Round 1141 (Div. 2)".into(),
            url: "https://codeforces.com/contest/1567/problem/B".into(),
            time_limit: 2000,
            memory_limit: 256,
            tests: vec![TestCase {
                id: None,
                input: "1\n1 1\n".into(),
                output: "3\n".into(),
            }],
            ..Default::default()
        };

        let sp = save_incoming_problem(&tmp, p, "cpp", StorageLayout::DotCph).unwrap();
        assert_eq!(sp.solution_file.file_name().unwrap(), "C_MEX_and_XOR.cpp");
        // Must never overwrite user's existing code!
        assert_eq!(
            fs::read_to_string(&sp.solution_file).unwrap(),
            "// my existing solution\n"
        );
        // Must create `.cph/*.prob`
        let scanned = scan_problems(&tmp, "cpp");
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].storage_mode(), "cph");
        assert_eq!(scanned[0].problem.tests.len(), 1);

        // Deleting removes `.prob` only, keeping user's `.cpp`!
        delete_stored_problem(&tmp, &sp).unwrap();
        assert!(existing_cpp.is_file());
        assert!(scan_problems(&tmp, "cpp").is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }
}
