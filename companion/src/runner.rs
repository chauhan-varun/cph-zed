//! Compile, execute, timeout-enforce, and judge competitive programming solutions.

use crate::model::{
    now_ms, RunBatchResult, Settings, TestCase, TestRunResult, Verdict,
};
use crate::storage::{normalize_language, StoredProblem};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct PreparedBinary {
    program: String,
    base_args: Vec<String>,
    temp_dir: Option<PathBuf>,
    compile_time_ms: u64,
}

impl Drop for PreparedBinary {
    fn drop(&mut self) {
        if let Some(dir) = self.temp_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn split_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;

    for ch in s.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                args.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(ch);
    }

    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

fn make_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!(
        "cph_zed_{prefix}_{}_{}",
        std::process::id(),
        now_ms()
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create temp build dir: {e}"))?;
    Ok(dir)
}

fn compile_solution(
    stored: &StoredProblem,
    settings: &Settings,
) -> Result<PreparedBinary, (String, u64)> {
    let lang = normalize_language(&stored.language);
    let sol = &stored.solution_file;
    if !sol.is_file() {
        return Err((format!("Solution file not found: {}", sol.display()), 0));
    }

    let start = Instant::now();

    match lang {
        "python" => {
            let parts = split_args(&settings.python_command);
            let program = parts
                .first()
                .cloned()
                .unwrap_or_else(|| "python3".to_string());
            let mut base_args = if parts.len() > 1 {
                parts[1..].to_vec()
            } else {
                Vec::new()
            };
            base_args.push(sol.to_string_lossy().to_string());
            Ok(PreparedBinary {
                program,
                base_args,
                temp_dir: None,
                compile_time_ms: 0,
            })
        }
        "cpp" => {
            let temp_dir = make_temp_dir("cpp").map_err(|e| (e, 0))?;
            let bin = temp_dir.join(if cfg!(windows) { "sol.exe" } else { "sol" });

            let mut cmd = Command::new(&settings.cpp_compiler);
            for arg in split_args(&settings.cpp_flags) {
                cmd.arg(arg);
            }
            if settings.online_judge {
                cmd.arg("-DONLINE_JUDGE");
            } else {
                cmd.arg("-DLOCAL");
            }
            cmd.arg(sol).arg("-o").arg(&bin);

            let out = cmd
                .output()
                .map_err(|e| (format!("Failed to run {}: {e}", settings.cpp_compiler), 0))?;
            let elapsed = start.elapsed().as_millis() as u64;
            if !out.status.success() {
                let _ = fs::remove_dir_all(&temp_dir);
                let mut msg = String::new();
                msg.push_str(&String::from_utf8_lossy(&out.stderr));
                msg.push_str(&String::from_utf8_lossy(&out.stdout));
                return Err((msg.trim().to_string(), elapsed));
            }

            Ok(PreparedBinary {
                program: bin.to_string_lossy().to_string(),
                base_args: Vec::new(),
                temp_dir: Some(temp_dir),
                compile_time_ms: elapsed,
            })
        }
        "rust" => {
            let temp_dir = make_temp_dir("rs").map_err(|e| (e, 0))?;
            let bin = temp_dir.join(if cfg!(windows) { "sol.exe" } else { "sol" });

            let mut cmd = Command::new(&settings.rust_compiler);
            for arg in split_args(&settings.rust_flags) {
                cmd.arg(arg);
            }
            if settings.online_judge {
                cmd.arg("--cfg").arg("ONLINE_JUDGE");
            }
            cmd.arg(sol).arg("-o").arg(&bin);

            let out = cmd
                .output()
                .map_err(|e| (format!("Failed to run {}: {e}", settings.rust_compiler), 0))?;
            let elapsed = start.elapsed().as_millis() as u64;
            if !out.status.success() {
                let _ = fs::remove_dir_all(&temp_dir);
                let mut msg = String::new();
                msg.push_str(&String::from_utf8_lossy(&out.stderr));
                msg.push_str(&String::from_utf8_lossy(&out.stdout));
                return Err((msg.trim().to_string(), elapsed));
            }

            Ok(PreparedBinary {
                program: bin.to_string_lossy().to_string(),
                base_args: Vec::new(),
                temp_dir: Some(temp_dir),
                compile_time_ms: elapsed,
            })
        }
        "java" => {
            let temp_dir = make_temp_dir("java").map_err(|e| (e, 0))?;
            let out = Command::new(&settings.java_compiler)
                .arg("-d")
                .arg(&temp_dir)
                .arg(sol)
                .output()
                .map_err(|e| (format!("Failed to run {}: {e}", settings.java_compiler), 0))?;
            let elapsed = start.elapsed().as_millis() as u64;
            if !out.status.success() {
                let _ = fs::remove_dir_all(&temp_dir);
                let mut msg = String::new();
                msg.push_str(&String::from_utf8_lossy(&out.stderr));
                msg.push_str(&String::from_utf8_lossy(&out.stdout));
                return Err((msg.trim().to_string(), elapsed));
            }

            let main_class = sol
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Main")
                .to_string();

            Ok(PreparedBinary {
                program: settings.java_runner.clone(),
                base_args: vec![
                    "-cp".to_string(),
                    temp_dir.to_string_lossy().to_string(),
                    main_class,
                ],
                temp_dir: Some(temp_dir),
                compile_time_ms: elapsed,
            })
        }
        other => Err((format!("Unsupported language: {other}"), 0)),
    }
}

fn run_single_process(
    binary: &PreparedBinary,
    work_dir: &Path,
    input: &str,
    timeout_ms: u64,
    online_judge: bool,
) -> Result<(String, String, Option<i32>, u64, bool), String> {
    let mut cmd = Command::new(&binary.program);
    cmd.args(&binary.base_args)
        .current_dir(work_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if online_judge {
        cmd.env("ONLINE_JUDGE", "1");
    } else {
        cmd.env("LOCAL", "1");
    }

    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn solution process: {e}"))?;

    // Write stdin in a background thread so large inputs never block stdout/stderr reading.
    if let Some(mut stdin) = child.stdin.take() {
        let data = input.as_bytes().to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }

    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let timeout = Duration::from_millis(timeout_ms.max(100));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let st = child.wait().map_err(|e| format!("wait failed: {e}"))?;
                    break st;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("try_wait failed: {e}")),
        }
    };

    let elapsed = start.elapsed().as_millis() as u64;
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    const MAX_CAPTURE: usize = 256 * 1024;
    let stdout = truncate_utf8(&stdout_bytes, MAX_CAPTURE);
    let stderr = truncate_utf8(&stderr_bytes, MAX_CAPTURE);

    Ok((stdout, stderr, status.code(), elapsed, timed_out))
}

fn truncate_utf8(bytes: &[u8], limit: usize) -> String {
    if bytes.len() <= limit {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        let mut s = String::from_utf8_lossy(&bytes[..limit]).into_owned();
        s.push_str("\n... [output truncated]");
        s
    }
}

pub fn outputs_match(actual: &str, expected: &str, ignore_trailing_ws: bool) -> bool {
    if !ignore_trailing_ws {
        return actual.replace("\r\n", "\n") == expected.replace("\r\n", "\n");
    }

    let normalize = |s: &str| -> Vec<String> {
        let mut lines: Vec<String> = s
            .replace("\r\n", "\n")
            .split('\n')
            .map(|line| line.trim_end().to_string())
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines
    };

    normalize(actual) == normalize(expected)
}

fn run_custom_checker(
    command: &str,
    work_dir: &Path,
    input: &str,
    expected: &str,
    actual: &str,
) -> (bool, Option<String>) {
    let temp = match make_temp_dir("checker") {
        Ok(d) => d,
        Err(e) => return (false, Some(e)),
    };
    let in_f = temp.join("in.txt");
    let exp_f = temp.join("expected.txt");
    let act_f = temp.join("actual.txt");
    let _ = fs::write(&in_f, input);
    let _ = fs::write(&exp_f, expected);
    let _ = fs::write(&act_f, actual);

    let full_cmd = format!(
        "{command} \"{}\" \"{}\" \"{}\"",
        in_f.display(),
        exp_f.display(),
        act_f.display()
    );

    let result = Command::new("sh")
        .arg("-c")
        .arg(full_cmd)
        .current_dir(work_dir)
        .output();

    let _ = fs::remove_dir_all(&temp);

    match result {
        Ok(out) => {
            let mut msg = String::new();
            msg.push_str(&String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                if !msg.is_empty() {
                    msg.push('\n');
                }
                msg.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            let trimmed = msg.trim().to_string();
            let note = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
            (out.status.success(), note)
        }
        Err(e) => (false, Some(format!("Checker failed to execute: {e}"))),
    }
}

/// Compile once and run all (or a subset of) test cases for a problem.
pub fn run_problem_tests(
    stored: &StoredProblem,
    settings: &Settings,
    indices: Option<Vec<usize>>,
) -> RunBatchResult {
    let target_indices: Vec<usize> = match indices {
        Some(list) => list
            .into_iter()
            .filter(|&i| i < stored.problem.tests.len())
            .collect(),
        None => (0..stored.problem.tests.len()).collect(),
    };

    let total = stored.problem.tests.len();
    let timeout_ms = if stored.problem.time_limit > 0 {
        // Give a generous grace margin over the judge time limit for local overhead.
        (stored.problem.time_limit as u64).max(settings.default_timeout_ms)
    } else {
        settings.default_timeout_ms
    };

    let binary = match compile_solution(stored, settings) {
        Ok(b) => b,
        Err((err, compile_time_ms)) => {
            let results = target_indices
                .into_iter()
                .map(|i| TestRunResult {
                    index: i,
                    verdict: Verdict::Ce,
                    actual_output: String::new(),
                    stderr: String::new(),
                    time_ms: 0,
                    exit_code: None,
                    message: Some("Compilation failed".to_string()),
                })
                .collect();
            return RunBatchResult {
                problem_id: stored.id.clone(),
                solution_file: stored.solution_file.to_string_lossy().to_string(),
                compile_error: Some(err),
                compile_time_ms,
                results,
                passed: 0,
                total,
                timestamp_ms: now_ms(),
            };
        }
    };

    let mut results = Vec::with_capacity(target_indices.len());
    let mut passed = 0;

    let use_checker = stored.problem.custom_checker.enabled
        && !stored.problem.custom_checker.command.trim().is_empty();

    for idx in target_indices {
        let tc: &TestCase = &stored.problem.tests[idx];
        let res = match run_single_process(
            &binary,
            &stored.dir,
            &tc.input,
            timeout_ms,
            settings.online_judge,
        ) {
            Ok((actual, stderr, code, time_ms, timed_out)) => {
                if timed_out {
                    TestRunResult {
                        index: idx,
                        verdict: Verdict::Tle,
                        actual_output: actual,
                        stderr,
                        time_ms,
                        exit_code: code,
                        message: Some(format!("Exceeded {timeout_ms}ms timeout")),
                    }
                } else if code != Some(0) {
                    TestRunResult {
                        index: idx,
                        verdict: Verdict::Re,
                        actual_output: actual,
                        stderr,
                        time_ms,
                        exit_code: code,
                        message: Some(format!(
                            "Exited with code {}",
                            code.map(|c| c.to_string())
                                .unwrap_or_else(|| "signal".to_string())
                        )),
                    }
                } else if use_checker {
                    let (ok, note) = run_custom_checker(
                        stored.problem.custom_checker.command.trim(),
                        &stored.dir,
                        &tc.input,
                        &tc.output,
                        &actual,
                    );
                    if ok {
                        passed += 1;
                    }
                    TestRunResult {
                        index: idx,
                        verdict: if ok { Verdict::Ac } else { Verdict::Wa },
                        actual_output: actual,
                        stderr,
                        time_ms,
                        exit_code: code,
                        message: note,
                    }
                } else if tc.output.trim().is_empty() {
                    TestRunResult {
                        index: idx,
                        verdict: Verdict::Done,
                        actual_output: actual,
                        stderr,
                        time_ms,
                        exit_code: code,
                        message: Some("No expected output set".to_string()),
                    }
                } else {
                    let ok = outputs_match(
                        &actual,
                        &tc.output,
                        settings.ignore_trailing_whitespace,
                    );
                    if ok {
                        passed += 1;
                    }
                    TestRunResult {
                        index: idx,
                        verdict: if ok { Verdict::Ac } else { Verdict::Wa },
                        actual_output: actual,
                        stderr,
                        time_ms,
                        exit_code: code,
                        message: None,
                    }
                }
            }
            Err(e) => TestRunResult {
                index: idx,
                verdict: Verdict::Re,
                actual_output: String::new(),
                stderr: e.clone(),
                time_ms: 0,
                exit_code: None,
                message: Some(e),
            },
        };
        results.push(res);
    }

    RunBatchResult {
        problem_id: stored.id.clone(),
        solution_file: stored.solution_file.to_string_lossy().to_string(),
        compile_error: None,
        compile_time_ms: binary.compile_time_ms,
        results,
        passed,
        total,
        timestamp_ms: now_ms(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_outputs_match_whitespace() {
        assert!(outputs_match("3\n8  \n19\n\n", "3\n8\n19", true));
        assert!(!outputs_match("3\n8\n20", "3\n8\n19", true));
        assert!(!outputs_match("3  \n", "3\n", false));
    }

    #[test]
    fn test_split_args() {
        assert_eq!(
            split_args(r#"-std=c++20 -O2 -DNAME="foo bar""#),
            vec!["-std=c++20", "-O2", "-DNAME=foo bar"]
        );
    }
}
