# CPH for Zed

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Zed Extension](https://img.shields.io/badge/Zed-Extension-orange)](https://zed.dev/extensions)

**Competitive Programming Helper** for Zed - seamlessly receive problems from [competitive-companion](https://github.com/jmerle/competitive-companion) and generate solution templates with test cases.

## Overview

CPH for Zed integrates with the popular [competitive-companion](https://github.com/jmerle/competitive-companion) browser extension to streamline your competitive programming workflow. Parse problems from **100+ online judges** including Codeforces, AtCoder, LeetCode, and more.

### Key Features

- 📋 **Problem Parsing**: Receive problems directly from competitive-companion
- 📝 **Smart Templates**: Generate solution files with language-specific templates (C++, Python, Rust, Java)
- 🧪 **Test Case Management**: Automatically create input/output test files
- 📁 **Organized Structure**: Problems are neatly organized by contest and problem name
- 🔗 **Metadata Tracking**: Keep track of problem URLs, time limits, and memory constraints

## Supported Online Judges

Works with all websites supported by competitive-companion, including:

- Codeforces
- AtCoder
- LeetCode
- CodeChef
- HackerRank
- SPOJ
- CSES
- And [100+ more](https://github.com/jmerle/competitive-companion#supported-websites)

## Installation

### From Zed Extensions (Recommended)

1. Open Zed
2. Open the Extensions panel (`Cmd+Shift+X` on macOS, `Ctrl+Shift+X` on Linux)
3. Search for "**Competitive Programming Helper**" or "**CPH**"
4. Click **Install**

### As Development Extension

```bash
git clone https://github.com/ashusevim/cph-zed.git
cd cph-zed
```

Then in Zed: **Extensions** → **Install Dev Extension** → Select the `cph-zed` directory

## Quick Start

### Step 1: Install competitive-companion

Install the browser extension:
- [Chrome Web Store](https://chromewebstore.google.com/detail/competitive-companion/cjnmckjndlpiamhfimnnjmnckgghkjbl)
- [Firefox Add-ons](https://addons.mozilla.org/en-US/firefox/addon/competitive-companion/)

### Step 2: Run the included companion app (TUI inside Zed's sidebar or Web GUI)

Zed's sandboxed WASM extension API does not allow custom sidebar panels or embedded webviews inside Zed (only built-in panels like Project, Outline, Terminal, and Agent can live in Zed's docks). This repository includes **`companion/` (`cph-companion`)**, which solves this in two ways:

1. **Inside Zed's left/right sidebar (`--tui`)** — runs an interactive color TUI (with mouse clicks, inline test case editing, problem picker, runner, and submit) right inside Zed's Terminal panel, which you can dock on the left sidebar just like the AI panel.
2. **Optional browser app window (`--open`)** — serves the VS Code CPH–style dark web UI at `http://127.0.0.1:27121` (browser stdout/stderr is silenced).

Both modes share the same background server:
- Listens for **Competitive Companion** on **ports `10045` and `27121`**
- Uses **VS Code CPH flat `.cph/` layout** by default (`<dir>/<problem>.<ext>` + `<dir>/.cph/.<filename>_<hash>.prob`), so existing VS Code CPH folders work immediately and existing solution files are never overwritten
- Defaults `--dir` to the **current directory** (`.`), so you can launch it from any contest folder (e.g. `cd /home/varun/dsa/contest && cph-companion --tui`)
- Auto-opens received problems in your active Zed window
- Compiles & runs single or all test cases (`AC`/`WA`/`TLE`/`RE`/`CE`), supports `ONLINE_JUDGE` toggle and optional **Custom Checker**
- Supports **cph-submit** via `http://127.0.0.1:27121/getSubmit`

```bash
cargo build --manifest-path companion/Cargo.toml --release
ln -sf "$(pwd)/companion/target/release/cph-companion" ~/.local/bin/cph-companion

# From any contest directory:
cph-companion --tui        # Interactive panel inside Zed's Terminal dock
cph-companion --open       # Or slim web GUI window
```

**TUI shortcuts (also clickable with mouse):** `r` Run All · `1`-`9` Run TC · `i`/`e` Edit Input/Expected (`Ctrl+S` save) · `n` New TC · `x` Delete TC · `s` Submit · `o` Toggle `ONLINE_JUDGE` · `p` Problem picker · `z` Open in Zed · `w` Open Web GUI · `D` Remove `.prob` (keeps source) · `q` Quit.

### Step 3: Parse a problem

1. Navigate to any problem on Codeforces, AtCoder, CSES, etc.
2. Click the **competitive-companion** icon in your browser
3. Solution files are created/reused right in your current directory, opened in Zed, and loaded live in CPH!

## Companion CLI Options

```
cph-companion [OPTIONS]

Options:
  -t, --tui                    Run interactive TUI inside Zed's sidebar terminal
  -p, --port <PORT>            GUI, API, cph-submit & companion port [default: 27121]
      --companion-port <PORT>  Extra Competitive Companion port (0 to disable) [default: 10045]
  -d, --dir <DIR>              Workspace directory [default: . (current directory)]
      --layout <MODE>          cph (flat .cph/*.prob) or folder [default: cph]
  -l, --language <LANG>        Default language: cpp, python, rust, java
      --host <HOST>            Bind address [default: 127.0.0.1]
      --open                   Open web GUI in a slim browser app window
  -h, --help                   Show help
```

## Slash Commands (Zed WASM Extension)

Use these slash commands in Zed's AI assistant panel (note: due to Zed's WASM sandbox, slash commands only print formatted info/commands and cannot write files or run binaries directly — use `cph-companion` above for live execution and GUI):

| Command | Description |
|---------|-------------|
| `/cph-fetch <json>` | Parse problem JSON and preview file paths |
| `/cph-run [n]` | Show terminal command to run test case `n` (or all) |
| `/cph-test` | Show terminal command to diff against all test cases |
| `/cph-server` | Show instructions to launch `cph-companion` |

## Generated File Structure

When you parse a problem, CPH creates this structure:

```
problems/
└── Codeforces_-_Educational_Round_123/
    └── A_Example_Problem/
        ├── A_Example_Problem.cpp    # Solution template
        ├── problem.json             # Problem metadata
        └── tests/
            ├── 1.in                 # Sample input 1
            ├── 1.out                # Expected output 1
            ├── 2.in                 # Sample input 2
            └── 2.out                # Expected output 2
```

## Solution Templates

### C++ Template (Default)

```cpp
#include <bits/stdc++.h>
using namespace std;

void solve() {
    // Your solution here
}

int main() {
    ios::sync_with_stdio(false);
    cin.tie(nullptr);
    
    int t = 1;
    // cin >> t;  // Uncomment for multiple test cases
    while (t--) solve();
    return 0;
}
```

Templates are also available for **Python**, **Rust**, and **Java**.

## Server CLI Options

```
cph-server [OPTIONS]

Options:
  -p, --port <PORT>        Port to listen on [default: 10045]
  -d, --dir <DIR>          Directory for problem files [default: .]
  -l, --language <LANG>    Template language: cpp, python, rust, java [default: cpp]
  -n, --notify             Enable desktop notifications [default: true]
  -h, --help               Print help
  -V, --version            Print version
```

## Requirements

- **Zed** editor (latest version recommended)
- **competitive-companion** browser extension
- **Rust** (for building the companion server)

## Contributing

Contributions are welcome! Please feel free to submit issues or pull requests.

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

## Related Projects

- [competitive-companion](https://github.com/jmerle/competitive-companion) - Browser extension for parsing problems
- [cph-server](https://crates.io/crates/cph-server) - Companion HTTP server (published separately)
- [CPH for VS Code](https://marketplace.visualstudio.com/items?itemName=DivyanshuAgrawal.competitive-programming-helper) - Similar extension for VS Code

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

- [jmerle](https://github.com/jmerle) for creating competitive-companion
- The Zed team for the excellent extension API
- The competitive programming community
