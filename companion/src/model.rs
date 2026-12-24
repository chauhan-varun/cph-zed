//! Data models for Competitive Companion problems, settings, test results, and cph-submit.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single test case with editable input and expected output.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TestCase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default)]
    pub input: String,
    #[serde(default)]
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum InputConfig {
    #[default]
    Stdin,
    File {
        #[serde(rename = "fileName")]
        file_name: String,
    },
    Regex {
        pattern: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum OutputConfig {
    #[default]
    Stdout,
    File {
        #[serde(rename = "fileName")]
        file_name: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JavaConfig {
    #[serde(rename = "mainClass", default)]
    pub main_class: String,
    #[serde(rename = "taskClass", default)]
    pub task_class: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LanguageConfig {
    #[serde(default)]
    pub java: JavaConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BatchInfo {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub size: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum TestType {
    #[default]
    Single,
    MultiNumber,
}

/// Optional custom checker configuration stored alongside a problem.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CustomChecker {
    #[serde(default)]
    pub enabled: bool,
    /// Shell command executed as: `<command> <input_file> <expected_file> <actual_file>`.
    /// Exit code 0 means AC; non-zero means WA.
    #[serde(default)]
    pub command: String,
}

/// Competitive Companion problem payload + optional CPH metadata.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Problem {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub interactive: bool,
    #[serde(rename = "memoryLimit", default = "default_memory_limit")]
    pub memory_limit: u32,
    #[serde(rename = "timeLimit", default = "default_time_limit")]
    pub time_limit: u32,
    #[serde(default)]
    pub tests: Vec<TestCase>,
    #[serde(rename = "testType", default)]
    pub test_type: TestType,
    #[serde(default)]
    pub input: InputConfig,
    #[serde(default)]
    pub output: OutputConfig,
    #[serde(default)]
    pub languages: LanguageConfig,
    #[serde(default)]
    pub batch: BatchInfo,
    #[serde(rename = "customChecker", default)]
    pub custom_checker: CustomChecker,
    /// Optional starter code template (e.g. GFG's `class Solution { ... }`).
    #[serde(rename = "codeTemplate", default, skip_serializing_if = "Option::is_none")]
    pub code_template: Option<String>,
    /// Used by VS Code CPH `.cph/*.prob` files to point directly at the solution file.
    #[serde(rename = "srcPath", default, skip_serializing_if = "Option::is_none")]
    pub src_path: Option<String>,
}

fn default_memory_limit() -> u32 {
    256
}

fn default_time_limit() -> u32 {
    2000
}

impl Problem {
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    pub fn safe_name(&self) -> String {
        sanitize_filename(&self.name)
    }

    pub fn safe_group(&self) -> String {
        if self.group.trim().is_empty() {
            "Local".to_string()
        } else {
            sanitize_filename(&self.group)
        }
    }

    pub fn time_limit_str(&self) -> String {
        let seconds = self.time_limit as f64 / 1000.0;
        format!("{:.1}s", seconds)
    }

    pub fn submit_url(&self) -> String {
        derive_submit_url(&self.url)
    }
}

pub fn sanitize_filename(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_underscore = false;

    for c in input.chars() {
        if c.is_alphanumeric() || c == '-' {
            out.push(c);
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }

    while out.ends_with('_') {
        out.pop();
    }

    if out.is_empty() {
        "problem".to_string()
    } else {
        out
    }
}

pub fn derive_submit_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }

    // Codeforces:
    //   https://codeforces.com/contest/2000/problem/D1 -> .../contest/2000/submit
    //   https://codeforces.com/gym/100001/problem/A    -> .../gym/100001/submit
    //   https://codeforces.com/problemset/problem/2000/D1 -> .../problemset/submit
    if trimmed.contains("codeforces.com/") {
        if let Some(idx) = trimmed.find("/problem/") {
            let prefix = &trimmed[..idx];
            if prefix.ends_with("/problemset") {
                return format!("{prefix}/submit");
            }
            return format!("{prefix}/submit");
        }
    }

    // AtCoder:
    //   https://atcoder.jp/contests/abc300/tasks/abc300_a -> .../contests/abc300/submit
    if trimmed.contains("atcoder.jp/contests/") {
        if let Some(idx) = trimmed.find("/tasks/") {
            return format!("{}/submit", &trimmed[..idx]);
        }
    }

    // CSES:
    //   https://cses.fi/problemset/task/1068 -> https://cses.fi/problemset/submit/1068/
    //   https://cses.fi/<section>/task/1068  -> https://cses.fi/<section>/submit/1068/
    if trimmed.contains("cses.fi/") && trimmed.contains("/task/") {
        return format!("{}/", trimmed.replacen("/task/", "/submit/", 1));
    }

    // CodeChef:
    //   https://www.codechef.com/problems/FOO         -> https://www.codechef.com/submit/FOO
    //   https://www.codechef.com/START100/problems/FOO -> https://www.codechef.com/START100/submit/FOO
    if trimmed.contains("codechef.com/") && trimmed.contains("/problems/") {
        return trimmed.replacen("/problems/", "/submit/", 1);
    }

    trimmed.to_string()
}

/// Persisted global settings stored in `<dir>/.cph-settings.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default = "default_language")]
    pub default_language: String,
    #[serde(default)]
    pub online_judge: bool,
    #[serde(default = "default_timeout_ms")]
    pub default_timeout_ms: u64,
    #[serde(default = "default_cpp_compiler")]
    pub cpp_compiler: String,
    #[serde(default = "default_cpp_flags")]
    pub cpp_flags: String,
    #[serde(default = "default_python_command")]
    pub python_command: String,
    #[serde(default = "default_rust_compiler")]
    pub rust_compiler: String,
    #[serde(default = "default_rust_flags")]
    pub rust_flags: String,
    #[serde(default = "default_java_compiler")]
    pub java_compiler: String,
    #[serde(default = "default_java_runner")]
    pub java_runner: String,
    #[serde(default = "default_language_ids")]
    pub cf_language_ids: BTreeMap<String, u32>,
    #[serde(default = "default_true")]
    pub ignore_trailing_whitespace: bool,
    #[serde(default)]
    pub editor_command: String,
    #[serde(default = "default_true")]
    pub auto_open_in_zed: bool,
}

fn default_language() -> String {
    "cpp".to_string()
}
fn default_timeout_ms() -> u64 {
    3000
}
fn default_cpp_compiler() -> String {
    "g++".to_string()
}
fn default_cpp_flags() -> String {
    "-std=c++20 -O2 -Wall".to_string()
}
fn default_python_command() -> String {
    "python3".to_string()
}
fn default_rust_compiler() -> String {
    "rustc".to_string()
}
fn default_rust_flags() -> String {
    "-O --edition=2021".to_string()
}
fn default_java_compiler() -> String {
    "javac".to_string()
}
fn default_java_runner() -> String {
    "java".to_string()
}
fn default_true() -> bool {
    true
}

fn default_language_ids() -> BTreeMap<String, u32> {
    let mut m = BTreeMap::new();
    m.insert("cpp".to_string(), 89); // GNU G++20 13.2
    m.insert("python".to_string(), 31); // Python 3
    m.insert("rust".to_string(), 75); // Rust 1.75
    m.insert("java".to_string(), 87); // Java 21
    m
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_language: default_language(),
            online_judge: false,
            default_timeout_ms: default_timeout_ms(),
            cpp_compiler: default_cpp_compiler(),
            cpp_flags: default_cpp_flags(),
            python_command: default_python_command(),
            rust_compiler: default_rust_compiler(),
            rust_flags: default_rust_flags(),
            java_compiler: default_java_compiler(),
            java_runner: default_java_runner(),
            cf_language_ids: default_language_ids(),
            ignore_trailing_whitespace: true,
            editor_command: String::new(),
            auto_open_in_zed: true,
        }
    }
}

/// Verdict for a single test case run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Ac,
    Wa,
    Tle,
    Re,
    Ce,
    Done,
}

/// Result of running a single test case.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestRunResult {
    pub index: usize,
    pub verdict: Verdict,
    pub actual_output: String,
    pub stderr: String,
    pub time_ms: u64,
    pub exit_code: Option<i32>,
    pub message: Option<String>,
}

/// Result of a compile + run batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunBatchResult {
    pub problem_id: String,
    pub solution_file: String,
    pub compile_error: Option<String>,
    pub compile_time_ms: u64,
    pub results: Vec<TestRunResult>,
    pub passed: usize,
    pub total: usize,
    pub timestamp_ms: u64,
}

/// Summary shown in the problem switcher list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemSummary {
    pub id: String,
    pub name: String,
    pub group: String,
    pub url: String,
    pub time_limit: u32,
    pub memory_limit: u32,
    pub test_count: usize,
    pub solution_file: String,
    pub language: String,
    pub passed: usize,
    pub run_count: usize,
    pub updated_at_ms: u64,
}

/// Full problem detail returned by `GET /api/problems/:id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemDetail {
    pub id: String,
    pub dir: String,
    pub solution_file: String,
    pub language: String,
    pub submit_url: String,
    pub storage_mode: String,
    pub problem: Problem,
    pub last_run: Option<RunBatchResult>,
    pub updated_at_ms: u64,
}

/// Queued submission served to the `cph-submit` browser extension at `GET /getSubmit`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSubmit {
    pub problem_id: String,
    pub problem_name: String,
    pub url: String,
    pub submit_url: String,
    pub source_code: String,
    pub language_id: u32,
    pub language: String,
    pub queued_at_ms: u64,
    pub picked_up: bool,
}

/// Exact payload format expected by `agrawal-d/cph-submit` on `GET /getSubmit`,
/// plus optional `language` and `submitUrl` extensions for non-Codeforces judges.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CphSubmitResponse {
    pub empty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submit_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl CphSubmitResponse {
    pub fn empty() -> Self {
        Self {
            empty: true,
            problem_name: None,
            url: None,
            submit_url: None,
            source_code: None,
            language_id: None,
            language: None,
        }
    }

    pub fn from_pending(p: &PendingSubmit) -> Self {
        Self {
            empty: false,
            problem_name: Some(p.problem_name.clone()),
            url: Some(p.url.clone()),
            submit_url: Some(p.submit_url.clone()),
            source_code: Some(p.source_code.clone()),
            language_id: Some(p.language_id),
            language: Some(p.language.clone()),
        }
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
