//! CPH for Zed - Competitive Programming Helper Extension
//!
//! This extension integrates with competitive-companion browser extension
//! to streamline competitive programming workflows in Zed editor.

mod file_generator;
mod problem;

use zed_extension_api::{
    self as zed, SlashCommand, SlashCommandOutput, SlashCommandOutputSection, Worktree,
};

/// The main extension struct
struct CphExtension;

impl zed::Extension for CphExtension {
    fn new() -> Self {
        CphExtension
    }

    fn run_slash_command(
        &self,
        command: SlashCommand,
        args: Vec<String>,
        worktree: Option<&Worktree>,
    ) -> Result<SlashCommandOutput, String> {
        match command.name.as_str() {
            "cph-fetch" => self.handle_fetch_command(args, worktree),
            "cph-run" => self.handle_run_command(args, worktree),
            "cph-test" => self.handle_test_command(args, worktree),
            "cph-server" => self.handle_server_command(args),
            unknown => Err(format!("Unknown command: {}", unknown)),
        }
    }
}

impl CphExtension {
    /// Handle /cph-fetch command - fetch problem from clipboard JSON
    fn handle_fetch_command(
        &self,
        args: Vec<String>,
        worktree: Option<&Worktree>,
    ) -> Result<SlashCommandOutput, String> {
        // Get the JSON from the first argument (user pastes it)
        let json = args.join(" ");
        
        if json.is_empty() {
            return Err(
                "Usage: /cph-fetch <problem JSON>\n\n\
                 Paste the problem JSON from competitive-companion.\n\n\
                 Tip: Use the companion server for automatic fetching:\n\
                 1. Run: cph-server start\n\
                 2. Click competitive-companion in browser\n\
                 3. Files are created automatically!"
                    .to_string(),
            );
        }

        // Parse the problem
        let problem = problem::Problem::from_json(&json)
            .map_err(|e| format!("Failed to parse problem JSON: {}", e))?;

        // Get workspace root
        let base_path = worktree
            .map(|w| w.root_path())
            .unwrap_or_else(|| ".".to_string());

        // Generate files
        let files = file_generator::ProblemFiles::new(&problem, "cpp", &base_path);

        let mut output_text = format!(
            "📋 Problem: {}\n\
             📁 Group: {}\n\
             🔗 URL: {}\n\
             ⏱️ Time: {}\n\
             💾 Memory: {} MB\n\
             📝 Tests: {}\n\n\
             Planned files:\n",
            problem.name,
            problem.group,
            problem.url,
            problem.time_limit_str(),
            problem.memory_limit,
            problem.tests.len()
        );

        // List all files to be created
        for (path, _) in files.all_files() {
            output_text.push_str(&format!("  • {}\n", path));
        }

        output_text.push_str(&format!(
            "\nNote: Zed's WASM sandbox prevents slash commands from writing files directly.\n\
             Run `cph-companion` to create files automatically on receive.\n\
             Target solution path: {}",
            files.solution_file
        ));

        Ok(SlashCommandOutput {
            text: output_text.clone(),
            sections: vec![SlashCommandOutputSection {
                range: (0..output_text.len()).into(),
                label: format!("CPH: {}", problem.name),
            }],
        })
    }

    /// Handle /cph-run command - compile and run solution
    fn handle_run_command(
        &self,
        args: Vec<String>,
        _worktree: Option<&Worktree>,
    ) -> Result<SlashCommandOutput, String> {
        let test_num = args.first().and_then(|s| s.parse::<usize>().ok());

        let text = match test_num {
            Some(n) => format!(
                "🏃 Running test case {}...\n\n\
                 To run tests, use your terminal:\n\
                 ```bash\n\
                 g++ -o solution solution.cpp && ./solution < tests/{}.in\n\
                 ```",
                n, n
            ),
            None => "🏃 Running all test cases...\n\n\
                     To run all tests, use your terminal:\n\
                     ```bash\n\
                     for i in tests/*.in; do\n\
                       echo \"Test: $i\"\n\
                       ./solution < \"$i\"\n\
                     done\n\
                     ```"
                .to_string(),
        };

        Ok(SlashCommandOutput {
            text: text.clone(),
            sections: vec![SlashCommandOutputSection {
                range: (0..text.len()).into(),
                label: "CPH: Run".to_string(),
            }],
        })
    }

    /// Handle /cph-test command - run solution and compare outputs
    fn handle_test_command(
        &self,
        _args: Vec<String>,
        _worktree: Option<&Worktree>,
    ) -> Result<SlashCommandOutput, String> {
        let text = "🧪 Testing solution against all cases...\n\n\
                    To test and compare outputs:\n\
                    ```bash\n\
                    for i in tests/*.in; do\n\
                      out=\"${i%.in}.out\"\n\
                      echo \"Test: $i\"\n\
                      ./solution < \"$i\" > actual.out\n\
                      diff -q actual.out \"$out\" && echo '✅ PASS' || echo '❌ FAIL'\n\
                    done\n\
                    ```"
        .to_string();

        Ok(SlashCommandOutput {
            text: text.clone(),
            sections: vec![SlashCommandOutputSection {
                range: (0..text.len()).into(),
                label: "CPH: Test".to_string(),
            }],
        })
    }

    /// Handle /cph-server command - info about the companion server
    fn handle_server_command(&self, args: Vec<String>) -> Result<SlashCommandOutput, String> {
        let subcommand = args.first().map(|s| s.as_str()).unwrap_or("help");

        let text = match subcommand {
            "start" => {
                "Starting CPH Companion...\n\n\
                 Note: Zed's WASM extension API does not support custom sidebar panels,\n\
                 binding local HTTP ports, or executing compilers directly.\n\n\
                 Run the included companion server + GUI from this repo:\n\
                 ```bash\n\
                 cargo run --manifest-path companion/Cargo.toml --release -- --dir ./problems --open\n\
                 ```\n\n\
                 It listens for:\n\
                 • Competitive Companion on :10045 and :27121\n\
                 • cph-submit on http://127.0.0.1:27121/getSubmit\n\
                 • CPH-style GUI at http://127.0.0.1:27121"
                    .to_string()
            }
            "stop" => "Stopping CPH Companion...\n\n\
                       Press Ctrl+C in the terminal running cph-companion."
                .to_string(),
            _ => {
                "CPH Companion Commands:\n\n\
                 • /cph-server start - How to launch the companion server + GUI\n\
                 • /cph-server stop  - How to stop the server\n\n\
                 The companion app listens for Competitive Companion & cph-submit,\n\
                 creates solution files, edits/saves test cases, and runs tests."
                    .to_string()
            }
        };

        Ok(SlashCommandOutput {
            text: text.clone(),
            sections: vec![SlashCommandOutputSection {
                range: (0..text.len()).into(),
                label: "CPH: Server".to_string(),
            }],
        })
    }
}

zed::register_extension!(CphExtension);
