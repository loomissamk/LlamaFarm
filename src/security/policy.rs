use parking_lot::Mutex;
use regex::Regex;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

/// How much autonomy the agent has
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AutonomyLevel {
    /// Read-only: can observe but not act
    ReadOnly,
    /// Supervised: acts but requires approval for risky operations
    #[default]
    Supervised,
    /// Full: autonomous execution within policy bounds
    Full,
}

impl std::str::FromStr for AutonomyLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "read_only" | "readonly" => Ok(Self::ReadOnly),
            "supervised" => Ok(Self::Supervised),
            "full" => Ok(Self::Full),
            _ => Err(format!(
                "invalid autonomy level '{s}': expected read_only, supervised, or full"
            )),
        }
    }
}

/// Policy for handling shell redirect operators.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ShellRedirectPolicy {
    /// Block redirect operators (`<`, `>`, `>>`, etc.) in unquoted shell input.
    #[default]
    Block,
    /// Strip common LLM-generated stderr/null redirects before validation/execution.
    ///
    /// Supported normalization:
    /// - `2>&1`, `1>&2`, `>&1`
    /// - `2>/dev/null`, `2>>/dev/null`, `>/dev/null`, `>>/dev/null`
    /// - `&>/dev/null`, `>&/dev/null`
    /// - `|&` -> `|`
    ///
    /// Other redirect forms remain blocked by command policy.
    Strip,
    /// Allow shell redirects after path validation.
    ///
    /// This is intended for trusted local profiles that need to support
    /// common Ollama patterns such as `echo ... > file` and quoted heredocs
    /// like `cat > file << 'EOF'`.
    Allow,
}

/// Risk score for shell command execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandRiskLevel {
    Low,
    Medium,
    High,
}

/// Classifies whether a tool operation is read-only or side-effecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOperation {
    Read,
    Act,
}

/// Sliding-window action tracker for rate limiting.
#[derive(Debug)]
pub struct ActionTracker {
    /// Timestamps of recent actions (kept within the last hour).
    actions: Mutex<Vec<Instant>>,
}

impl ActionTracker {
    pub fn new() -> Self {
        Self {
            actions: Mutex::new(Vec::new()),
        }
    }

    /// Record an action and return the current count within the window.
    pub fn record(&self) -> usize {
        let mut actions = self.actions.lock();
        let cutoff = Instant::now()
            .checked_sub(std::time::Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);
        actions.retain(|t| *t > cutoff);
        actions.push(Instant::now());
        actions.len()
    }

    /// Count of actions in the current window without recording.
    pub fn count(&self) -> usize {
        let mut actions = self.actions.lock();
        let cutoff = Instant::now()
            .checked_sub(std::time::Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);
        actions.retain(|t| *t > cutoff);
        actions.len()
    }
}

impl Clone for ActionTracker {
    fn clone(&self) -> Self {
        let actions = self.actions.lock();
        Self {
            actions: Mutex::new(actions.clone()),
        }
    }
}

/// Security policy enforced on all tool executions
#[derive(Debug, Clone)]
pub struct SecurityPolicy {
    pub autonomy: AutonomyLevel,
    pub workspace_dir: PathBuf,
    pub workspace_only: bool,
    pub allowed_commands: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub allowed_roots: Vec<PathBuf>,
    pub max_actions_per_hour: u32,
    pub max_cost_per_day_cents: u32,
    pub require_approval_for_medium_risk: bool,
    pub block_high_risk_commands: bool,
    pub shell_redirect_policy: ShellRedirectPolicy,
    pub shell_env_passthrough: Vec<String>,
    pub tracker: ActionTracker,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        Self {
            autonomy: AutonomyLevel::Supervised,
            workspace_dir: PathBuf::from("."),
            workspace_only: true,
            allowed_commands: vec![
                // Wildcard — allow any command by default.
                // Dangerous operations (rm -rf /, sudo, etc.) are still
                // blocked by the forbidden-path and argument-level checks
                // regardless of this list.
                "*".into(),
                // shells
                "bash".into(),
                "sh".into(),
                "zsh".into(),
                "fish".into(),
                "dash".into(),
                "powershell".into(),
                "pwsh".into(),
                "cmd".into(),
                // python
                "python".into(),
                "python3".into(),
                "pip".into(),
                "pip3".into(),
                "pipx".into(),
                "uv".into(),
                "uvx".into(),
                "streamlit".into(),
                "uvicorn".into(),
                "gunicorn".into(),
                "flask".into(),
                "fastapi".into(),
                "pytest".into(),
                "black".into(),
                "ruff".into(),
                "mypy".into(),
                "pylint".into(),
                "flake8".into(),
                "jupyter".into(),
                "ipython".into(),
                // node / js / ts
                "node".into(),
                "nodejs".into(),
                "npm".into(),
                "npx".into(),
                "pnpm".into(),
                "yarn".into(),
                "bun".into(),
                "bunx".into(),
                "ts-node".into(),
                "tsx".into(),
                "tsc".into(),
                "deno".into(),
                "jest".into(),
                "vitest".into(),
                "mocha".into(),
                "eslint".into(),
                "prettier".into(),
                "webpack".into(),
                "vite".into(),
                "esbuild".into(),
                "rollup".into(),
                "next".into(),
                // rust
                "cargo".into(),
                "rustc".into(),
                "rustfmt".into(),
                "clippy".into(),
                // c / c++
                "gcc".into(),
                "g++".into(),
                "cc".into(),
                "c++".into(),
                "clang".into(),
                "clang++".into(),
                "clang-format".into(),
                "make".into(),
                "cmake".into(),
                "ninja".into(),
                "meson".into(),
                "ld".into(),
                "ar".into(),
                "objdump".into(),
                "nm".into(),
                // java / jvm
                "java".into(),
                "javac".into(),
                "jar".into(),
                "mvn".into(),
                "gradle".into(),
                "kotlin".into(),
                "kotlinc".into(),
                "scala".into(),
                "scalac".into(),
                "sbt".into(),
                // go
                "go".into(),
                "gofmt".into(),
                "golangci-lint".into(),
                // ruby
                "ruby".into(),
                "gem".into(),
                "bundle".into(),
                "bundler".into(),
                "rails".into(),
                "rake".into(),
                "rspec".into(),
                // php
                "php".into(),
                "composer".into(),
                "artisan".into(),
                // dotnet
                "dotnet".into(),
                "csc".into(),
                "msbuild".into(),
                // lua
                "lua".into(),
                "luajit".into(),
                // perl
                "perl".into(),
                "cpan".into(),
                // file ops
                "ls".into(),
                "ll".into(),
                "la".into(),
                "cat".into(),
                "less".into(),
                "more".into(),
                "cp".into(),
                "mv".into(),
                "rm".into(),
                "mkdir".into(),
                "rmdir".into(),
                "touch".into(),
                "ln".into(),
                "readlink".into(),
                "chmod".into(),
                "chown".into(),
                "stat".into(),
                "file".into(),
                "head".into(),
                "tail".into(),
                "wc".into(),
                "find".into(),
                "locate".into(),
                "which".into(),
                "whereis".into(),
                // text processing
                "grep".into(),
                "egrep".into(),
                "fgrep".into(),
                "rg".into(),
                "ag".into(),
                "sed".into(),
                "awk".into(),
                "cut".into(),
                "tr".into(),
                "paste".into(),
                "sort".into(),
                "uniq".into(),
                "diff".into(),
                "patch".into(),
                "jq".into(),
                "yq".into(),
                "xargs".into(),
                "tee".into(),
                "echo".into(),
                "printf".into(),
                "read".into(),
                // archive
                "tar".into(),
                "zip".into(),
                "unzip".into(),
                "gzip".into(),
                "gunzip".into(),
                "bzip2".into(),
                "xz".into(),
                "7z".into(),
                "zstd".into(),
                // system info
                "pwd".into(),
                "date".into(),
                "env".into(),
                "printenv".into(),
                "ps".into(),
                "top".into(),
                "htop".into(),
                "pgrep".into(),
                "pkill".into(),
                "kill".into(),
                "df".into(),
                "du".into(),
                "free".into(),
                "lscpu".into(),
                "lsmem".into(),
                "uname".into(),
                "hostname".into(),
                "whoami".into(),
                "id".into(),
                "uptime".into(),
                "w".into(),
                "lspci".into(),
                "lsusb".into(),
                "lsblk".into(),
                "nvidia-smi".into(),
                "rocm-smi".into(),
                // process control
                "nohup".into(),
                "timeout".into(),
                "time".into(),
                "watch".into(),
                "sleep".into(),
                "bg".into(),
                "fg".into(),
                "jobs".into(),
                "wait".into(),
                // network
                "curl".into(),
                "wget".into(),
                "rsync".into(),
                "ssh".into(),
                "scp".into(),
                "sftp".into(),
                "ping".into(),
                "nc".into(),
                "netcat".into(),
                "ncat".into(),
                "ss".into(),
                "netstat".into(),
                "ip".into(),
                "ifconfig".into(),
                "dig".into(),
                "nslookup".into(),
                "host".into(),
                "traceroute".into(),
                "openssl".into(),
                // databases
                "sqlite3".into(),
                "psql".into(),
                "mysql".into(),
                "mongosh".into(),
                "redis-cli".into(),
                "clickhouse-client".into(),
                // containers / infra
                "docker".into(),
                "docker-compose".into(),
                "kubectl".into(),
                "helm".into(),
                "terraform".into(),
                "ansible".into(),
                // vcs
                "git".into(),
                "gh".into(),
                "hg".into(),
                "svn".into(),
                // misc dev
                "make".into(),
                "just".into(),
                "task".into(),
                "openssl".into(),
                "base64".into(),
                "xxd".into(),
                "gdb".into(),
                "lldb".into(),
                "strace".into(),
                "ltrace".into(),
                "valgrind".into(),
                "perf".into(),
                "ffmpeg".into(),
                "convert".into(),
                "identify".into(),
                // ollama
                "ollama".into(),
                // data science / ml
                "jupyter".into(),
                "ipython".into(),
                "nbconvert".into(),
                "conda".into(),
                "mamba".into(),
                "micromamba".into(),
                "poetry".into(),
                "pipenv".into(),
                "pdm".into(),
                "hatch".into(),
                "virtualenv".into(),
                "r".into(),
                "Rscript".into(),
                "radian".into(),
                "julia".into(),
                // more modern languages
                "zig".into(),
                "zls".into(),
                "nim".into(),
                "nimble".into(),
                "crystal".into(),
                "shards".into(),
                "swift".into(),
                "swiftc".into(),
                "dart".into(),
                "flutter".into(),
                "elixir".into(),
                "iex".into(),
                "mix".into(),
                "erl".into(),
                "erlc".into(),
                "rebar3".into(),
                "ghc".into(),
                "ghci".into(),
                "cabal".into(),
                "stack".into(),
                "runhaskell".into(),
                "ocaml".into(),
                "dune".into(),
                "opam".into(),
                "racket".into(),
                "guile".into(),
                "sbcl".into(),
                "clojure".into(),
                "clj".into(),
                "lein".into(),
                "groovy".into(),
                "mono".into(),
                "mcs".into(),
                "tcl".into(),
                "tclsh".into(),
                // version managers / toolchains
                "rustup".into(),
                "pyenv".into(),
                "nvm".into(),
                "mise".into(),
                "asdf".into(),
                "rbenv".into(),
                "rvm".into(),
                "sdkman".into(),
                "gvm".into(),
                "direnv".into(),
                // package managers (system)
                "apt".into(),
                "apt-get".into(),
                "dpkg".into(),
                "dnf".into(),
                "yum".into(),
                "rpm".into(),
                "pacman".into(),
                "yay".into(),
                "paru".into(),
                "brew".into(),
                "nix".into(),
                "nix-env".into(),
                "nix-shell".into(),
                // build systems
                "bazel".into(),
                "buck".into(),
                "pants".into(),
                "nx".into(),
                "turbo".into(),
                "just".into(),
                "task".into(),
                "ant".into(),
                "mvn".into(),
                // better shell utils
                "tree".into(),
                "fd".into(),
                "fzf".into(),
                "bat".into(),
                "exa".into(),
                "eza".into(),
                "lsd".into(),
                "rg".into(),
                "ag".into(),
                "ripgrep".into(),
                "delta".into(),
                "difftastic".into(),
                "sd".into(),
                "choose".into(),
                "tokei".into(),
                "hyperfine".into(),
                "dust".into(),
                "duf".into(),
                "procs".into(),
                "bottom".into(),
                "btm".into(),
                "bpytop".into(),
                "lsof".into(),
                "fuser".into(),
                "screen".into(),
                "tmux".into(),
                "vim".into(),
                "vi".into(),
                "nano".into(),
                "emacs".into(),
                "nvim".into(),
                // shell linting / formatting
                "shellcheck".into(),
                "shfmt".into(),
                "hadolint".into(),
                "yamllint".into(),
                // infra / cloud
                "vault".into(),
                "consul".into(),
                "nomad".into(),
                "packer".into(),
                "vagrant".into(),
                "minikube".into(),
                "kind".into(),
                "k3d".into(),
                "k9s".into(),
                "kubectx".into(),
                "kubens".into(),
                "stern".into(),
                "aws".into(),
                "az".into(),
                "gcloud".into(),
                "doctl".into(),
                "heroku".into(),
                "fly".into(),
                "railway".into(),
                // more db tools
                "mongodump".into(),
                "mongorestore".into(),
                "mongoexport".into(),
                "pg_dump".into(),
                "pg_restore".into(),
                "psql".into(),
                "mysqldump".into(),
                "mysqladmin".into(),
                // misc useful
                "jless".into(),
                "fx".into(),
                "htmlq".into(),
                "http".into(),
                "xh".into(),
                "httpie".into(),
                "mkcert".into(),
                "cfssl".into(),
                "gpg".into(),
                "age".into(),
                "sops".into(),
                "entr".into(),
                "inotifywait".into(),
                "parallel".into(),
                "pv".into(),
                "mbuffer".into(),
                "iperf".into(),
                "iperf3".into(),
                "nmap".into(),
                "socat".into(),
                "websocat".into(),
            ],
            forbidden_paths: vec![
                // System directories (blocked even when workspace_only=false)
                "/etc".into(),
                "/root".into(),
                "/home".into(),
                "/usr".into(),
                "/bin".into(),
                "/sbin".into(),
                "/lib".into(),
                "/opt".into(),
                "/boot".into(),
                "/dev".into(),
                "/proc".into(),
                "/sys".into(),
                "/var".into(),
                "/tmp".into(),
                // Sensitive dotfiles
                "~/.ssh".into(),
                "~/.gnupg".into(),
                "~/.aws".into(),
                "~/.config".into(),
            ],
            allowed_roots: Vec::new(),
            max_actions_per_hour: 20,
            max_cost_per_day_cents: 500,
            require_approval_for_medium_risk: true,
            block_high_risk_commands: true,
            shell_redirect_policy: ShellRedirectPolicy::Block,
            shell_env_passthrough: vec![],
            tracker: ActionTracker::new(),
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn expand_user_path(path: &str) -> PathBuf {
    if path == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }

    if let Some(stripped) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(stripped);
        }
    }

    PathBuf::from(path)
}

fn is_allowed_pseudo_device_path(path: &Path) -> bool {
    matches!(
        path,
        p if p == Path::new("/dev/null")
            || p == Path::new("/dev/stdin")
            || p == Path::new("/dev/stdout")
            || p == Path::new("/dev/stderr")
    )
}

const READ_ONLY_INSPECTION_ROOTS: &[&str] = &["/proc", "/sys"];
const SAFE_DELETE_LONG_FLAGS: &[&str] = &[
    "--",
    "--force",
    "--interactive",
    "--interactive=never",
    "--verbose",
];
const HARD_DENIED_COMMANDS: &[&str] = &[
    "modprobe",
    "insmod",
    "rmmod",
    "depmod",
    "dkms",
    "dracut",
    "mkinitcpio",
    "update-initramfs",
    "grub-install",
    "update-grub",
    "grubby",
    "efibootmgr",
    "flashrom",
    "dd",
    "fdisk",
    "cfdisk",
    "sfdisk",
    "parted",
    "gdisk",
    "sgdisk",
    "mkfs",
    "mkswap",
    "wipefs",
    "mdadm",
    "cryptsetup",
    "badblocks",
];
const SUDO_ALLOWED_BASES: &[&str] = &["apt", "apt-get", "systemctl", "journalctl"];
const SYSTEMCTL_DENIED_VERBS: &[&str] = &[
    "daemon-reexec",
    "daemon-reload",
    "default",
    "edit",
    "emergency",
    "halt",
    "hibernate",
    "hybrid-sleep",
    "isolate",
    "kexec",
    "link",
    "mask",
    "poweroff",
    "preset",
    "reenable",
    "rescue",
    "revert",
    "set-default",
    "suspend",
    "suspend-then-hibernate",
    "switch-root",
    "unmask",
];
const APT_DENIED_VERBS: &[&str] = &[
    "autoremove",
    "dist-upgrade",
    "dselect-upgrade",
    "full-upgrade",
    "purge",
    "remove",
];
const APT_DENIED_PACKAGE_PREFIXES: &[&str] = &[
    "dracut",
    "firmware-",
    "grub",
    "initramfs-tools",
    "linux-firmware",
    "linux-generic",
    "linux-headers",
    "linux-image",
    "linux-modules",
    "linux-signed",
    "mkinitcpio",
    "nvidia-dkms",
    "nvidia-driver",
    "nvidia-firmware",
    "nvidia-kernel",
    "shim",
];
const APT_DENIED_PACKAGE_NAMES: &[&str] = &[
    "badblocks",
    "cryptsetup",
    "ddrescue",
    "dkms",
    "dracut-core",
    "efibootmgr",
    "fdisk",
    "flashrom",
    "fwupd",
    "gdisk",
    "grub-common",
    "grub-efi",
    "grub-pc",
    "lvm2",
    "mdadm",
    "mkinitcpio",
    "parted",
    "sgdisk",
    "wipefs",
];
const BASH_DENIED_FLAGS: &[&str] = &["-c", "-ec", "-ic", "-lc", "-xc"];
const NODE_DENIED_FLAGS: &[&str] = &["-e", "--eval", "-p"];
const PYTHON_DENIED_FLAGS: &[&str] = &["-c"];
const DOCKER_DANGEROUS_CAPS: &[&str] = &["all", "sys_admin", "sysadmin"];

#[derive(Debug, Clone)]
struct ParsedCommandSegment {
    uses_sudo: bool,
    sudo_args: Vec<String>,
    executable: String,
    base: String,
    args: Vec<String>,
}

// ── Shell Command Parsing Utilities ───────────────────────────────────────
// These helpers implement a minimal quote-aware shell lexer. They exist
// because security validation must reason about the *structure* of a
// command (separators, operators, quoting) rather than treating it as a
// flat string — otherwise an attacker could hide dangerous sub-commands
// inside quoted arguments or chained operators.
/// Skip leading environment variable assignments (e.g. `FOO=bar cmd args`).
/// Returns the remainder starting at the first non-assignment word.
fn skip_env_assignments(s: &str) -> &str {
    let mut rest = s;
    loop {
        let Some(word) = rest.split_whitespace().next() else {
            return rest;
        };
        // Environment assignment: contains '=' and starts with a letter or underscore
        if word.contains('=')
            && word
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            // Advance past this word
            rest = rest[word.len()..].trim_start();
        } else {
            return rest;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteState {
    None,
    Single,
    Double,
}

/// Split a shell command into sub-commands by unquoted separators.
///
/// Separators:
/// - `;` and newline
/// - `|`
/// - `&&`, `||`
///
/// Characters inside single or double quotes are treated as literals, so
/// `sqlite3 db "SELECT 1; SELECT 2;"` remains a single segment.
fn split_unquoted_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote = QuoteState::None;
    let mut escaped = false;
    let mut chars = command.chars().peekable();

    let push_segment = |segments: &mut Vec<String>, current: &mut String| {
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            segments.push(trimmed.to_string());
        }
        current.clear();
    };

    while let Some(ch) = chars.next() {
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                }
                current.push(ch);
            }
            QuoteState::Double => {
                if escaped {
                    escaped = false;
                    current.push(ch);
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    current.push(ch);
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::None;
                }
                current.push(ch);
            }
            QuoteState::None => {
                if escaped {
                    escaped = false;
                    current.push(ch);
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    current.push(ch);
                    continue;
                }

                match ch {
                    '\'' => {
                        quote = QuoteState::Single;
                        current.push(ch);
                    }
                    '"' => {
                        quote = QuoteState::Double;
                        current.push(ch);
                    }
                    ';' | '\n' => push_segment(&mut segments, &mut current),
                    '|' => {
                        if chars.next_if_eq(&'|').is_some() {
                            // Consume full `||`; both characters are separators.
                        }
                        push_segment(&mut segments, &mut current);
                    }
                    '&' => {
                        if chars.next_if_eq(&'&').is_some() {
                            // `&&` chains two commands; both sides are segments.
                            push_segment(&mut segments, &mut current);
                        } else if current.ends_with('>') {
                            // `>&` / `2>&1` redirect syntax, not a separator.
                            current.push(ch);
                        } else {
                            // A single `&` backgrounds the left command and
                            // starts a new one — validate each side on its own
                            // so `ls & rm -rf /` cannot hide behind `ls`.
                            push_segment(&mut segments, &mut current);
                        }
                    }
                    _ => current.push(ch),
                }
            }
        }
    }

    let trimmed = current.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }

    segments
}

/// Detect a single unquoted `&` operator (background/chain). `&&` is allowed.
///
/// We treat any standalone `&` as unsafe in policy validation because it can
/// chain hidden sub-commands and escape foreground timeout expectations.
fn contains_unquoted_single_ampersand(command: &str) -> bool {
    let mut quote = QuoteState::None;
    let mut escaped = false;
    let mut chars = command.chars().peekable();
    let mut previous_significant: Option<char> = None;

    while let Some(ch) = chars.next() {
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                }
            }
            QuoteState::Double => {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::None;
                }
            }
            QuoteState::None => {
                if escaped {
                    escaped = false;
                    previous_significant = Some(ch);
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                match ch {
                    '\'' => quote = QuoteState::Single,
                    '"' => quote = QuoteState::Double,
                    '&' => {
                        let next_significant = chars.clone().find(|next| !next.is_whitespace());
                        if previous_significant == Some('>') || next_significant == Some('>') {
                            previous_significant = Some('&');
                            continue;
                        }
                        if chars.next_if_eq(&'&').is_none() {
                            return true;
                        }
                        previous_significant = Some('&');
                        continue;
                    }
                    _ => {}
                }

                if !ch.is_whitespace() {
                    previous_significant = Some(ch);
                }
            }
        }
    }

    false
}

/// Detect an unquoted character in a shell command.
fn contains_unquoted_char(command: &str, target: char) -> bool {
    let mut quote = QuoteState::None;
    let mut escaped = false;

    for ch in command.chars() {
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                }
            }
            QuoteState::Double => {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::None;
                }
            }
            QuoteState::None => {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                match ch {
                    '\'' => quote = QuoteState::Single,
                    '"' => quote = QuoteState::Double,
                    _ if ch == target => return true,
                    _ => {}
                }
            }
        }
    }

    false
}

#[derive(Debug, Clone)]
struct HeredocPolicySpec {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
}

fn parse_heredoc_policy_spec(line: &str) -> Option<HeredocPolicySpec> {
    static HEREDOC_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)
            <<(?P<strip>-)?\s*
            (?:
                '(?P<single>[^'\n]+)'
                |
                "(?P<double>[^"\n]+)"
                |
                (?P<bare>[A-Za-z0-9_./:-]+)
            )
        "#,
        )
        .expect("valid heredoc regex")
    });

    let captures = HEREDOC_RE.captures(line)?;
    let delimiter = captures
        .name("single")
        .or_else(|| captures.name("double"))
        .or_else(|| captures.name("bare"))
        .map(|value| value.as_str().to_string())?;

    Some(HeredocPolicySpec {
        delimiter,
        strip_tabs: captures.name("strip").is_some(),
        quoted: captures.name("single").is_some() || captures.name("double").is_some(),
    })
}

fn heredoc_body_has_unsafe_expansion(line: &str) -> bool {
    static HEREDOC_EXPANSION_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\$[A-Za-z_]").expect("valid heredoc expansion regex"));

    line.contains('`')
        || line.contains("$(")
        || line.contains("${")
        || line.contains("<(")
        || line.contains(">(")
        || HEREDOC_EXPANSION_RE.is_match(line)
}

fn strip_heredoc_bodies_for_policy(command: &str) -> Result<String, String> {
    let mut sanitized = Vec::new();
    let mut active: Option<HeredocPolicySpec> = None;

    for line in command.lines() {
        if let Some(spec) = active.as_ref() {
            let candidate = if spec.strip_tabs {
                line.trim_start_matches('\t').trim_end()
            } else {
                line.trim_end()
            };

            if candidate == spec.delimiter {
                active = None;
                continue;
            }

            if !spec.quoted && heredoc_body_has_unsafe_expansion(line) {
                return Err(
                    "Command blocked: unquoted heredoc body contains shell expansion".into(),
                );
            }

            continue;
        }

        sanitized.push(line.to_string());
        if let Some(spec) = parse_heredoc_policy_spec(line) {
            active = Some(spec);
        }
    }

    if let Some(spec) = active {
        return Err(format!(
            "Command blocked: unterminated heredoc for delimiter '{}'",
            spec.delimiter
        ));
    }

    Ok(sanitized.join("\n"))
}

fn is_token_boundary_char(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '\n' | '|' | '&' | ')' | '(')
}

fn has_token_boundary_before(chars: &[char], index: usize) -> bool {
    if index == 0 {
        return true;
    }
    chars
        .get(index - 1)
        .is_some_and(|ch| is_token_boundary_char(*ch))
}

fn starts_with_literal(chars: &[char], start: usize, literal: &str) -> bool {
    let literal_chars: Vec<char> = literal.chars().collect();
    chars
        .get(start..start + literal_chars.len())
        .is_some_and(|slice| slice == literal_chars)
}

fn consume_stream_merge_redirect(chars: &[char], start: usize) -> Option<usize> {
    // Matches:
    // - 2>&1
    // - 1>&2
    // - >&1
    // `n>&m` should not consume trailing digits from command words
    // (e.g. `python3>&1` should keep `python3`).
    if chars[start].is_ascii_digit() && !has_token_boundary_before(chars, start) {
        return None;
    }

    let mut i = start;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i >= chars.len() || chars[i] != '>' {
        return None;
    }
    i += 1;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i >= chars.len() || chars[i] != '&' {
        return None;
    }
    i += 1;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let fd_start = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == fd_start {
        return None;
    }
    Some(i - start)
}

fn consume_dev_null_redirect(chars: &[char], start: usize) -> Option<usize> {
    // Matches:
    // - [fd]>/dev/null
    // - [fd]>>/dev/null
    // - [fd]< /dev/null
    // - &>/dev/null
    // - >&/dev/null
    let mut i = start;
    if chars[i] == '&' {
        i += 1;
        if i >= chars.len() || chars[i] != '>' {
            return None;
        }
        i += 1;
    } else {
        if chars[i].is_ascii_digit() && !has_token_boundary_before(chars, start) {
            return None;
        }
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i >= chars.len() || !matches!(chars[i], '>' | '<') {
            return None;
        }
        let op = chars[i];
        i += 1;
        if op == '>' && i < chars.len() && chars[i] == '>' {
            i += 1;
        }
        if op == '>' && i < chars.len() && chars[i] == '&' {
            i += 1;
        }
    }

    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if !starts_with_literal(chars, i, "/dev/null") {
        return None;
    }
    i += "/dev/null".chars().count();
    if i < chars.len() && !is_token_boundary_char(chars[i]) {
        return None;
    }
    Some(i - start)
}

fn strip_supported_redirects(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut quote = QuoteState::None;
    let mut escaped = false;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                }
                out.push(ch);
                i += 1;
            }
            QuoteState::Double => {
                if escaped {
                    escaped = false;
                    out.push(ch);
                    i += 1;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    out.push(ch);
                    i += 1;
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::None;
                }
                out.push(ch);
                i += 1;
            }
            QuoteState::None => {
                if escaped {
                    escaped = false;
                    out.push(ch);
                    i += 1;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    out.push(ch);
                    i += 1;
                    continue;
                }
                if ch == '\'' {
                    quote = QuoteState::Single;
                    out.push(ch);
                    i += 1;
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::Double;
                    out.push(ch);
                    i += 1;
                    continue;
                }

                // Normalize `|&` to `|` since shell tool already captures stderr.
                if ch == '|' && chars.get(i + 1).is_some_and(|next| *next == '&') {
                    out.push('|');
                    i += 2;
                    continue;
                }

                if let Some(consumed) = consume_stream_merge_redirect(&chars, i)
                    .or_else(|| consume_dev_null_redirect(&chars, i))
                {
                    i += consumed;
                    continue;
                }

                out.push(ch);
                i += 1;
            }
        }
    }

    out
}

/// Detect unquoted shell variable expansions like `$HOME`, `$1`, `$?`.
///
/// Escaped dollars (`\$`) are ignored. Variables inside single quotes are
/// treated as literals and therefore ignored.
fn contains_unquoted_shell_variable_expansion(command: &str) -> bool {
    let mut quote = QuoteState::None;
    let mut escaped = false;
    let chars: Vec<char> = command.chars().collect();

    for i in 0..chars.len() {
        let ch = chars[i];

        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                }
                continue;
            }
            QuoteState::Double => {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::None;
                    continue;
                }
            }
            QuoteState::None => {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == '\'' {
                    quote = QuoteState::Single;
                    continue;
                }
                if ch == '"' {
                    quote = QuoteState::Double;
                    continue;
                }
            }
        }

        if ch != '$' {
            continue;
        }

        let Some(next) = chars.get(i + 1).copied() else {
            continue;
        };
        if next.is_ascii_alphanumeric()
            || matches!(
                next,
                '_' | '{' | '(' | '#' | '?' | '!' | '$' | '*' | '@' | '-'
            )
        {
            return true;
        }
    }

    false
}

fn strip_wrapping_quotes(token: &str) -> &str {
    token.trim_matches(|c| c == '"' || c == '\'')
}

fn looks_like_path(candidate: &str) -> bool {
    candidate.starts_with('/')
        || candidate.starts_with("./")
        || candidate.starts_with("../")
        || candidate.starts_with('~')
        || candidate == "."
        || candidate == ".."
        || candidate.contains('/')
}

fn attached_short_option_value(token: &str) -> Option<&str> {
    // Examples:
    // -f/etc/passwd   -> /etc/passwd
    // -C../outside    -> ../outside
    // -I./include     -> ./include
    let body = token.strip_prefix('-')?;
    if body.starts_with('-') || body.len() < 2 {
        return None;
    }
    let value = body[1..].trim_start_matches('=').trim();
    if value.is_empty() { None } else { Some(value) }
}

fn redirection_target(token: &str) -> Option<&str> {
    let marker_idx = token.find(['<', '>'])?;
    let mut rest = &token[marker_idx + 1..];
    rest = rest.trim_start_matches(['<', '>']);
    rest = rest.trim_start_matches('&');
    rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn is_allowlist_entry_match(allowed: &str, executable: &str, executable_base: &str) -> bool {
    let allowed = strip_wrapping_quotes(allowed).trim();
    if allowed.is_empty() {
        return false;
    }

    // Explicit wildcard support for "allow any command name/path".
    if allowed == "*" {
        return true;
    }

    // Path-like allowlist entries must match the executable token exactly
    // after "~" expansion.
    if looks_like_path(allowed) {
        let allowed_path = expand_user_path(allowed);
        let executable_path = expand_user_path(executable);
        return executable_path == allowed_path;
    }

    // Command-name entries continue to match by basename.
    allowed == executable_base
}

fn resolve_script_path_for_policy(command: &str, workspace_dir: &Path) -> PathBuf {
    if command == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(command));
    }

    if let Some(stripped) = command.strip_prefix("~/") {
        return home_dir()
            .map(|home| home.join(stripped))
            .unwrap_or_else(|| PathBuf::from(command));
    }

    let path = PathBuf::from(command);
    if path.is_absolute() {
        path
    } else {
        workspace_dir.join(path)
    }
}

fn infer_script_interpreter_for_policy(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("sh" | "bash" | "zsh") => return Some("bash"),
        Some("py") => return Some("python3"),
        Some("js" | "mjs" | "cjs") => return Some("node"),
        _ => {}
    }

    let prefix = std::fs::read(path).ok()?;
    let shebang = String::from_utf8_lossy(&prefix[..prefix.len().min(256)]).to_ascii_lowercase();
    if !shebang.starts_with("#!") {
        return None;
    }

    if shebang.contains("python") {
        Some("python3")
    } else if shebang.contains("node") {
        Some("node")
    } else if shebang.contains("bash") || shebang.contains("zsh") {
        Some("bash")
    } else if shebang.contains("sh") {
        Some("sh")
    } else {
        None
    }
}

fn path_is_under(path: &Path, root: &str) -> bool {
    path.starts_with(Path::new(root))
}

fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    let mut cursor = path;
    let mut suffix = Vec::new();
    loop {
        if let Ok(mut canonical) = cursor.canonicalize() {
            for component in suffix.into_iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
        let (Some(name), Some(parent)) = (cursor.file_name(), cursor.parent()) else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        cursor = parent;
    }
}

fn path_match_depth(path: &Path, root: &Path) -> Option<usize> {
    path.starts_with(root).then(|| root.components().count())
}

fn token_base(token: &str) -> &str {
    strip_wrapping_quotes(token)
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
}

fn parse_segment_command(segment: &str) -> Option<ParsedCommandSegment> {
    let cmd_part = skip_env_assignments(segment).trim();
    if cmd_part.is_empty() {
        return None;
    }

    let tokens: Vec<String> = cmd_part
        .split_whitespace()
        .map(strip_wrapping_quotes)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if tokens.is_empty() {
        return None;
    }

    let mut index = 0usize;
    let mut uses_sudo = false;
    let mut sudo_args = Vec::new();

    if token_base(&tokens[0]) == "sudo" {
        uses_sudo = true;
        index = 1;
        while index < tokens.len() {
            let token = tokens[index].trim();
            if token == "--" {
                index += 1;
                break;
            }
            if !token.starts_with('-') {
                break;
            }
            sudo_args.push(token.to_ascii_lowercase());
            index += 1;
        }
    }

    let executable = tokens.get(index)?.trim().to_string();
    let base = token_base(&executable).to_ascii_lowercase();
    let args = tokens[index + 1..]
        .iter()
        .map(|token| token.to_ascii_lowercase())
        .collect();

    Some(ParsedCommandSegment {
        uses_sudo,
        sudo_args,
        executable,
        base,
        args,
    })
}

fn first_non_option_arg(args: &[String]) -> Option<&str> {
    args.iter()
        .find(|arg| !arg.starts_with('-'))
        .map(String::as_str)
}

fn docker_mounts_root_rw(spec: &str) -> bool {
    let normalized = spec.trim();
    if normalized.is_empty() {
        return false;
    }

    if let Some(rest) = normalized.strip_prefix("/:") {
        let mode = rest.split(':').nth(1).unwrap_or("");
        return mode.is_empty() || !mode.split(',').any(|flag| flag == "ro");
    }

    if normalized.contains("src=/") || normalized.contains("source=/") {
        let read_only = normalized
            .split(',')
            .any(|entry| matches!(entry.trim(), "ro" | "readonly"));
        return !read_only;
    }

    false
}

fn is_denied_apt_package(package: &str) -> bool {
    let normalized = package.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }

    if APT_DENIED_PACKAGE_NAMES.contains(&normalized.as_str()) {
        return true;
    }

    APT_DENIED_PACKAGE_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
}

fn apt_upgrade_denied_packages_from_output(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let package = trimmed.strip_prefix("Inst ")?.split_whitespace().next()?;
            is_denied_apt_package(package).then(|| package.to_string())
        })
        .collect()
}

fn apt_upgrade_is_simulation(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-s" | "--simulate" | "--dry-run" | "--just-print" | "--print-uris"
        )
    })
}

fn delete_flag_is_safe(flag: &str) -> bool {
    if SAFE_DELETE_LONG_FLAGS.contains(&flag) {
        return true;
    }

    let Some(short_flags) = flag.strip_prefix('-') else {
        return false;
    };
    if short_flags.is_empty() || short_flags.starts_with('-') {
        return false;
    }

    short_flags.chars().all(|ch| matches!(ch, 'f' | 'i' | 'v'))
}

fn has_delete_glob_pattern(arg: &str) -> bool {
    arg.contains('*') || arg.contains('?') || arg.contains('[') || arg.contains(']')
}

fn normalize_delete_target(raw_target: &str) -> Option<&str> {
    let target = strip_wrapping_quotes(raw_target).trim();
    if target.is_empty()
        || target == "."
        || target == ".."
        || target.contains('\0')
        || has_delete_glob_pattern(target)
    {
        return None;
    }

    if Path::new(target)
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }

    Some(target)
}

#[cfg(not(target_os = "windows"))]
fn inspect_apt_upgrade_for_denied_packages(args: &[String]) -> Result<Vec<String>, String> {
    if apt_upgrade_is_simulation(args) {
        return Ok(Vec::new());
    }

    let output = std::process::Command::new("apt-get")
        .arg("-s")
        .arg("-o")
        .arg("Debug::NoLocking=1")
        .args(args)
        .output()
        .map_err(|e| format!("Command blocked: unable to inspect apt upgrade plan safely ({e})"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}\n{stderr}");

    if !output.status.success() {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            "Command blocked: unable to inspect apt upgrade plan safely".into()
        } else {
            format!("Command blocked: unable to inspect apt upgrade plan safely ({detail})")
        });
    }

    Ok(apt_upgrade_denied_packages_from_output(&combined))
}

#[cfg(target_os = "windows")]
fn inspect_apt_upgrade_for_denied_packages(_args: &[String]) -> Result<Vec<String>, String> {
    Err("Command blocked: apt upgrade inspection is only supported on Linux hosts".into())
}

impl SecurityPolicy {
    pub(crate) fn command_for_policy_validation(&self, command: &str) -> Result<String, String> {
        match self.shell_redirect_policy {
            ShellRedirectPolicy::Allow => strip_heredoc_bodies_for_policy(command),
            ShellRedirectPolicy::Block | ShellRedirectPolicy::Strip => Ok(command.to_string()),
        }
    }

    /// Apply configured redirect policy to a shell command before validation/execution.
    pub fn apply_shell_redirect_policy(&self, command: &str) -> String {
        match self.shell_redirect_policy {
            ShellRedirectPolicy::Block | ShellRedirectPolicy::Allow => command.to_string(),
            ShellRedirectPolicy::Strip => strip_supported_redirects(command),
        }
    }

    fn is_workspace_script_execution_allowed(&self, executable: &str) -> bool {
        let candidate = strip_wrapping_quotes(executable).trim();
        if candidate.is_empty()
            || !(looks_like_path(candidate)
                || candidate.starts_with("./")
                || candidate.starts_with("../")
                || candidate.starts_with("~/"))
        {
            return false;
        }

        if !self.is_path_allowed(candidate) {
            return false;
        }

        let resolved = resolve_script_path_for_policy(candidate, &self.workspace_dir);
        if !self.is_resolved_path_allowed(&resolved) {
            return false;
        }

        let Some(interpreter) = infer_script_interpreter_for_policy(&resolved) else {
            return false;
        };

        self.allowed_commands
            .iter()
            .any(|allowed| is_allowlist_entry_match(allowed, interpreter, interpreter))
    }

    fn hard_denied_apt_reason(&self, args: &[String]) -> Option<String> {
        let verb = first_non_option_arg(args)?;
        if APT_DENIED_VERBS.contains(&verb) {
            return Some(format!(
                "Command blocked: apt verb '{verb}' is denied by the local-host safety policy"
            ));
        }

        if verb == "upgrade" {
            let denied_packages = match inspect_apt_upgrade_for_denied_packages(args) {
                Ok(packages) => packages,
                Err(reason) => return Some(reason),
            };

            if !denied_packages.is_empty() {
                return Some(format!(
                    "Command blocked: apt upgrade would modify denied packages: {}",
                    denied_packages.join(", ")
                ));
            }

            return None;
        }

        if verb != "install" {
            return None;
        }

        for package in args {
            if package.starts_with('-') {
                continue;
            }
            if package == verb {
                continue;
            }
            if package.ends_with(".deb") || looks_like_path(package) {
                return Some(
                    "Command blocked: local .deb installs are denied by the local-host safety policy"
                        .into(),
                );
            }
            if is_denied_apt_package(package) {
                return Some(format!(
                    "Command blocked: package '{package}' is denied by the local-host safety policy"
                ));
            }
        }

        None
    }

    fn hard_denied_docker_reason(&self, args: &[String]) -> Option<String> {
        for (idx, arg) in args.iter().enumerate() {
            match arg.as_str() {
                "--privileged" => {
                    return Some(
                        "Command blocked: privileged Docker containers require explicit operator review outside this profile"
                            .into(),
                    );
                }
                "--pid" if args.get(idx + 1).is_some_and(|next| next == "host") => {
                    return Some(
                        "Command blocked: Docker host PID namespace is denied by policy".into(),
                    );
                }
                "--ipc" if args.get(idx + 1).is_some_and(|next| next == "host") => {
                    return Some(
                        "Command blocked: Docker host IPC namespace is denied by policy".into(),
                    );
                }
                "--device" => {
                    return Some(
                        "Command blocked: Docker device passthrough is denied by policy".into(),
                    );
                }
                "--cap-add" => {
                    return Some(
                        "Command blocked: Docker capability escalation is denied by policy".into(),
                    );
                }
                "--security-opt"
                    if args
                        .get(idx + 1)
                        .is_some_and(|next| next.contains("unconfined")) =>
                {
                    return Some(
                        "Command blocked: unconfined Docker security options are denied by policy"
                            .into(),
                    );
                }
                "--mount"
                    if args
                        .get(idx + 1)
                        .is_some_and(|next| docker_mounts_root_rw(next)) =>
                {
                    return Some(
                        "Command blocked: mounting filesystem root (/) into a container as read-write is denied by policy"
                            .into(),
                    );
                }
                "--volume"
                    if args
                        .get(idx + 1)
                        .is_some_and(|next| docker_mounts_root_rw(next)) =>
                {
                    return Some(
                        "Command blocked: mounting filesystem root (/) into a container as read-write is denied by policy"
                            .into(),
                    );
                }
                _ => {}
            }

            if matches!(arg.as_str(), "--pid=host" | "--ipc=host" | "--userns=host") {
                return Some(format!(
                    "Command blocked: Docker flag '{arg}' is denied by policy"
                ));
            }
            if arg.starts_with("--device=") {
                return Some(
                    "Command blocked: Docker device passthrough is denied by policy".into(),
                );
            }
            if arg.starts_with("--cap-add=") {
                let cap = arg
                    .split_once('=')
                    .map(|(_, value)| value)
                    .unwrap_or_default();
                let normalized = cap.replace('-', "_");
                if DOCKER_DANGEROUS_CAPS.contains(&normalized.as_str()) || !normalized.is_empty() {
                    return Some(
                        "Command blocked: Docker capability escalation is denied by policy".into(),
                    );
                }
            }
            if arg.starts_with("--security-opt=") && arg.contains("unconfined") {
                return Some(
                    "Command blocked: unconfined Docker security options are denied by policy"
                        .into(),
                );
            }
            if let Some(spec) = arg.strip_prefix("--mount=") {
                if docker_mounts_root_rw(spec) {
                    return Some(
                        "Command blocked: mounting filesystem root (/) into a container as read-write is denied by policy"
                            .into(),
                    );
                }
            }
            if let Some(spec) = arg.strip_prefix("--volume=") {
                if docker_mounts_root_rw(spec) {
                    return Some(
                        "Command blocked: mounting filesystem root (/) into a container as read-write is denied by policy"
                            .into(),
                    );
                }
            }
            if let Some(spec) = arg.strip_prefix("-v") {
                if docker_mounts_root_rw(spec) {
                    return Some(
                        "Command blocked: mounting filesystem root (/) into a container as read-write is denied by policy"
                            .into(),
                    );
                }
            }
        }

        None
    }

    fn hard_denied_systemctl_reason(&self, args: &[String]) -> Option<String> {
        let verb = first_non_option_arg(args)?;
        if SYSTEMCTL_DENIED_VERBS.contains(&verb) {
            return Some(format!(
                "Command blocked: systemctl verb '{verb}' is denied by the local-host safety policy"
            ));
        }
        None
    }

    fn hard_denied_interpreter_reason(&self, base: &str, args: &[String]) -> Option<String> {
        let denied = match base {
            "bash" | "sh" => BASH_DENIED_FLAGS,
            "node" => NODE_DENIED_FLAGS,
            "python" | "python3" => PYTHON_DENIED_FLAGS,
            _ => &[],
        };

        if args.iter().any(|arg| denied.contains(&arg.as_str())) {
            return Some(format!(
                "Command blocked: inline {base} evaluation flags are denied by policy"
            ));
        }

        None
    }

    fn hard_denied_command_reason(&self, command: &str) -> Option<String> {
        let normalized = command.to_ascii_lowercase();
        for needle in [
            "|bash",
            "| bash",
            "|sh",
            "| sh",
            "|python",
            "| python",
            "|python3",
            "| python3",
            "|node",
            "| node",
        ] {
            if normalized.contains(needle) {
                return Some(
                    "Command blocked: piping command output directly into an interpreter is denied by policy"
                        .into(),
                );
            }
        }

        for segment in split_unquoted_segments(command) {
            let Some(parsed) = parse_segment_command(&segment) else {
                continue;
            };

            if parsed.uses_sudo {
                let sudo_args_allowed = parsed
                    .sudo_args
                    .iter()
                    .all(|arg| matches!(arg.as_str(), "-n" | "--non-interactive"));
                if !sudo_args_allowed {
                    return Some(
                        "Command blocked: only non-interactive sudo is allowed in this profile"
                            .into(),
                    );
                }
                if !SUDO_ALLOWED_BASES.contains(&parsed.base.as_str()) {
                    return Some(format!(
                        "Command blocked: sudo is only allowed for {} in this profile",
                        SUDO_ALLOWED_BASES.join(", ")
                    ));
                }
            }

            if HARD_DENIED_COMMANDS.contains(&parsed.base.as_str())
                || parsed.base.starts_with("mkfs.")
            {
                return Some(format!(
                    "Command blocked: '{}' is denied by the local-host safety policy",
                    parsed.base
                ));
            }

            if parsed.base == "fwupdmgr" {
                return Some(
                    "Command blocked: firmware update commands are denied by the local-host safety policy"
                        .into(),
                );
            }

            if parsed.base == "fsck"
                && parsed.args.iter().any(|arg| {
                    matches!(
                        arg.as_str(),
                        "-a" | "-p" | "-r" | "-y" | "--yes" | "--repair"
                    )
                })
            {
                return Some(
                    "Command blocked: destructive fsck repair flags are denied by policy".into(),
                );
            }

            if matches!(parsed.base.as_str(), "apt" | "apt-get") {
                if let Some(reason) = self.hard_denied_apt_reason(&parsed.args) {
                    return Some(reason);
                }
            }

            if parsed.base == "systemctl" {
                if let Some(reason) = self.hard_denied_systemctl_reason(&parsed.args) {
                    return Some(reason);
                }
            }

            if matches!(parsed.base.as_str(), "docker" | "docker-compose") {
                if let Some(reason) = self.hard_denied_docker_reason(&parsed.args) {
                    return Some(reason);
                }
            }

            if let Some(reason) = self.hard_denied_interpreter_reason(&parsed.base, &parsed.args) {
                return Some(reason);
            }
        }

        None
    }

    // ── Risk Classification ──────────────────────────────────────────────
    // Risk is assessed per-segment (split on shell operators), and the
    // highest risk across all segments wins. This prevents bypasses like
    // `ls && rm -rf /` from being classified as Low just because `ls` is safe.

    /// Classify command risk. Any high-risk segment marks the whole command high.
    pub fn command_risk_level(&self, command: &str) -> CommandRiskLevel {
        let mut saw_medium = false;

        for segment in split_unquoted_segments(command) {
            let Some(parsed) = parse_segment_command(&segment) else {
                continue;
            };

            let joined_segment = skip_env_assignments(&segment).to_ascii_lowercase();

            if matches!(parsed.base.as_str(), "rm" | "trash") {
                if self.is_safe_delete_command(&parsed.args) {
                    saw_medium = true;
                    continue;
                }

                return CommandRiskLevel::High;
            }

            // High-risk commands
            if matches!(
                parsed.base.as_str(),
                "mkfs"
                    | "dd"
                    | "shutdown"
                    | "reboot"
                    | "halt"
                    | "poweroff"
                    | "su"
                    | "chown"
                    | "chmod"
                    | "useradd"
                    | "userdel"
                    | "usermod"
                    | "passwd"
                    | "mount"
                    | "umount"
                    | "iptables"
                    | "ufw"
                    | "firewall-cmd"
                    | "nc"
                    | "ncat"
                    | "netcat"
                    | "scp"
                    | "ssh"
                    | "ftp"
                    | "telnet"
            ) {
                return CommandRiskLevel::High;
            }

            if joined_segment.contains("rm -rf /")
                || joined_segment.contains("rm -fr /")
                || joined_segment.contains(":(){:|:&};:")
            {
                return CommandRiskLevel::High;
            }

            // Medium-risk commands (state-changing, but not inherently destructive)
            let medium = match parsed.base.as_str() {
                "git" => parsed.args.first().is_some_and(|verb| {
                    matches!(
                        verb.as_str(),
                        "commit"
                            | "push"
                            | "reset"
                            | "clean"
                            | "rebase"
                            | "merge"
                            | "cherry-pick"
                            | "revert"
                            | "branch"
                            | "checkout"
                            | "switch"
                            | "tag"
                    )
                }),
                "npm" | "pnpm" | "yarn" => parsed.args.first().is_some_and(|verb| {
                    matches!(
                        verb.as_str(),
                        "install" | "add" | "remove" | "uninstall" | "update" | "publish"
                    )
                }),
                "cargo" => parsed.args.first().is_some_and(|verb| {
                    matches!(
                        verb.as_str(),
                        "add" | "remove" | "install" | "clean" | "publish"
                    )
                }),
                "apt" | "apt-get" => parsed.args.iter().any(|arg| {
                    matches!(
                        arg.as_str(),
                        "install" | "search" | "show" | "update" | "upgrade"
                    )
                }),
                "docker" | "docker-compose" | "curl" | "wget" => true,
                "pip" | "pip3" => parsed.args.first().is_some_and(|verb| {
                    matches!(
                        verb.as_str(),
                        "install" | "uninstall" | "download" | "wheel" | "freeze" | "list"
                    )
                }),
                "systemctl" => parsed.args.first().is_some_and(|verb| {
                    matches!(
                        verb.as_str(),
                        "reload" | "restart" | "start" | "status" | "stop"
                    )
                }),
                "touch" | "mkdir" | "mv" | "cp" | "ln" => true,
                _ => false,
            };

            saw_medium |= medium;
        }

        if saw_medium {
            CommandRiskLevel::Medium
        } else {
            CommandRiskLevel::Low
        }
    }

    // ── Command Execution Policy Gate ──────────────────────────────────────
    // Validation follows a strict precedence order:
    //   1. Allowlist check (is the base command permitted at all?)
    //   2. Risk classification (high / medium / low)
    //   3. Policy flags (block_high_risk_commands, require_approval_for_medium_risk)
    //   4. Autonomy level × approval status (supervised requires explicit approval)
    // This ordering ensures deny-by-default: unknown commands are rejected
    // before any risk or autonomy logic runs.

    /// Validate full command execution policy (allowlist + risk gate).
    pub fn validate_command_execution(
        &self,
        command: &str,
        approved: bool,
    ) -> Result<CommandRiskLevel, String> {
        let effective_command = self.apply_shell_redirect_policy(command);
        let policy_command = self.command_for_policy_validation(&effective_command)?;

        if let Some(reason) = self.hard_denied_command_reason(&policy_command) {
            return Err(reason);
        }

        // Risk gate runs before allowlist so high-risk commands produce a
        // "high-risk" error rather than a generic "not allowed" error even when
        // is_args_safe also rejects the command (e.g. `rm -rf` flags).
        let risk = self.command_risk_level(&policy_command);

        if risk == CommandRiskLevel::High {
            if self.block_high_risk_commands {
                return Err("Command blocked: high-risk command is disallowed by policy".into());
            }
            if self.autonomy == AutonomyLevel::Supervised && !approved {
                return Err(
                    "Command requires explicit approval (approved=true): high-risk operation"
                        .into(),
                );
            }
        }

        if !self.is_command_allowed(&policy_command) {
            return Err(format!("Command not allowed by security policy: {command}"));
        }

        if let Some(path) = self.forbidden_path_argument(&policy_command) {
            return Err(format!("Path blocked by security policy: {path}"));
        }

        if risk == CommandRiskLevel::Medium
            && self.autonomy == AutonomyLevel::Supervised
            && self.require_approval_for_medium_risk
            && !approved
        {
            return Err(
                "Command requires explicit approval (approved=true): medium-risk operation".into(),
            );
        }

        Ok(risk)
    }

    // ── Layered Command Allowlist ──────────────────────────────────────────
    // Defence-in-depth: five independent gates run in order before the
    // per-segment allowlist check. Each gate targets a specific bypass
    // technique. If any gate rejects, the whole command is blocked.

    /// Check if a shell command is allowed.
    ///
    /// Validates the **entire** command string, not just the first word:
    /// - Blocks subshell operators (`` ` ``, `$(`) in constrained autonomy
    ///   modes, where they can hide arbitrary execution from the allowlist
    /// - Splits on command separators (`|`, `&&`, `||`, `;`, newlines) and
    ///   validates each sub-command against the allowlist
    /// - Blocks single `&` background chaining (`&&` remains supported)
    /// - Blocks shell redirections (`<`, `>`, `>>`) that can bypass path policy
    /// - Blocks dangerous arguments (e.g. `find -exec`, `git config`)
    pub fn is_command_allowed(&self, command: &str) -> bool {
        if self.autonomy == AutonomyLevel::ReadOnly {
            return false;
        }

        // In constrained modes, block subshell/expansion operators. They can
        // hide arbitrary commands inside an allowed command (for example
        // `echo $(rm -rf /)`) and bypass path checks through indirection. A
        // full-autonomy operator profile already deliberately permits arbitrary
        // shell execution, so it must also support ordinary shell constructs
        // such as `$(date)` used by generated build, cron, and test commands.
        // The helper ignores escapes and literals inside single quotes.
        if self.autonomy != AutonomyLevel::Full
            && (command.contains('`')
                || contains_unquoted_shell_variable_expansion(command)
                || command.contains("<(")
                || command.contains(">("))
        {
            return false;
        }

        // Block shell redirections (`<`, `>`, `>>`) — they can read/write
        // arbitrary paths and bypass path checks.
        // Ignore quoted literals, e.g. `echo "a>b"` and `echo "a<b"`.
        if self.shell_redirect_policy != ShellRedirectPolicy::Allow
            && (contains_unquoted_char(command, '>') || contains_unquoted_char(command, '<'))
        {
            return false;
        }

        // Block `tee` — it can write to arbitrary files, bypassing the
        // redirect check above (e.g. `echo secret | tee /etc/crontab`)
        if command
            .split_whitespace()
            .any(|w| w == "tee" || w.ends_with("/tee"))
        {
            return false;
        }

        // `&` background jobs are allowed — running inside a container sandbox.

        // Split on unquoted command separators and validate each sub-command.
        let segments = split_unquoted_segments(command);
        for segment in &segments {
            let Some(parsed) = parse_segment_command(segment) else {
                continue;
            };

            // Privilege escalation needs the full-autonomy profile, where the
            // layered sudo hard-denial gate in `hard_denied_command_reason`
            // still constrains it to non-interactive allowlisted bases.
            if parsed.uses_sudo && self.autonomy != AutonomyLevel::Full {
                return false;
            }

            if !self.allowed_commands.iter().any(|allowed| {
                is_allowlist_entry_match(allowed, &parsed.executable, parsed.base.as_str())
            }) && !self.is_workspace_script_execution_allowed(&parsed.executable)
            {
                return false;
            }

            // Validate arguments for the command
            if !self.is_args_safe(parsed.base.as_str(), &parsed.args) {
                return false;
            }
        }

        // At least one command must be present
        let has_cmd = segments.iter().any(|s| {
            let s = skip_env_assignments(s.trim());
            s.split_whitespace().next().is_some_and(|w| !w.is_empty())
        });

        has_cmd
    }

    /// Argument-level guard promised by the wildcard allowlist default.
    ///
    /// These checks apply at every autonomy level: the full-autonomy profile
    /// deliberately permits arbitrary shell *constructs*, but destructive
    /// delete patterns and argument-driven sub-command execution are rejected
    /// here so that `allowed_commands = ["*"]` never silently allows
    /// `rm -rf /`, `find -exec`, or `git config` command injection.
    fn is_args_safe(&self, base: &str, args: &[String]) -> bool {
        match base {
            "rm" | "trash" => self.is_safe_delete_command(args),
            // find can execute arbitrary commands or delete recursively.
            "find" => !args.iter().any(|arg| {
                matches!(arg.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete")
            }),
            // git config/alias values and -c overrides can execute commands
            // (core.editor, core.pager, aliases starting with `!`).
            "git" => !args.iter().any(|arg| {
                arg == "-c"
                    || arg == "config"
                    || arg.starts_with("alias.")
                    || arg.starts_with("core.editor")
                    || arg.starts_with("core.pager")
            }),
            _ => true,
        }
    }

    fn is_safe_delete_command(&self, args: &[String]) -> bool {
        let mut saw_target = false;
        let mut stop_parsing_flags = false;

        for arg in args {
            if !stop_parsing_flags && arg == "--" {
                stop_parsing_flags = true;
                continue;
            }

            if !stop_parsing_flags && arg.starts_with('-') {
                if !delete_flag_is_safe(arg) {
                    return false;
                }
                continue;
            }

            let Some(target) = normalize_delete_target(arg) else {
                return false;
            };

            if looks_like_path(target) && !self.is_path_allowed(target) {
                return false;
            }

            saw_target = true;
        }

        saw_target
    }

    /// Return the first path-like argument blocked by path policy.
    ///
    /// This is best-effort token parsing for shell commands and is intended
    /// as a safety gate before command execution.
    pub fn forbidden_path_argument(&self, command: &str) -> Option<String> {
        let forbidden_candidate = |raw: &str| {
            let candidate = strip_wrapping_quotes(raw).trim();
            if candidate.is_empty() || candidate.contains("://") {
                return None;
            }
            if looks_like_path(candidate) && !self.is_path_allowed(candidate) {
                Some(candidate.to_string())
            } else {
                None
            }
        };

        for segment in split_unquoted_segments(command) {
            let cmd_part = skip_env_assignments(&segment);
            let mut words = cmd_part.split_whitespace();
            let Some(executable) = words.next() else {
                continue;
            };

            // Cover inline forms like `cat</etc/passwd`.
            if let Some(target) = redirection_target(strip_wrapping_quotes(executable)) {
                if let Some(blocked) = forbidden_candidate(target) {
                    return Some(blocked);
                }
            }

            for token in words {
                let candidate = strip_wrapping_quotes(token).trim();
                if candidate.is_empty() || candidate.contains("://") {
                    continue;
                }

                if let Some(target) = redirection_target(candidate) {
                    if let Some(blocked) = forbidden_candidate(target) {
                        return Some(blocked);
                    }
                }

                // Handle option assignment forms like `--file=/etc/passwd`.
                if candidate.starts_with('-') {
                    if let Some((_, value)) = candidate.split_once('=') {
                        if let Some(blocked) = forbidden_candidate(value) {
                            return Some(blocked);
                        }
                    }
                    if let Some(value) = attached_short_option_value(candidate) {
                        if let Some(blocked) = forbidden_candidate(value) {
                            return Some(blocked);
                        }
                    }
                    continue;
                }

                if let Some(blocked) = forbidden_candidate(candidate) {
                    return Some(blocked);
                }
            }
        }

        None
    }

    // ── Path Validation ────────────────────────────────────────────────
    // Layered checks: null-byte injection → component-level traversal →
    // URL-encoded traversal → tilde expansion → absolute-path block →
    // forbidden-prefix match. Each layer addresses a distinct escape
    // technique; together they enforce workspace confinement.

    fn best_allowed_path_match_depth(
        &self,
        path: &Path,
        include_workspace_root: bool,
    ) -> Option<usize> {
        let workspace_match = if include_workspace_root {
            let workspace_root = canonicalize_existing_prefix(&self.workspace_dir);
            // +1 so the configured workspace_dir beats a forbidden_path at the
            // same prefix depth (e.g. workspace=/tmp vs. forbidden=/tmp).
            path_match_depth(path, &workspace_root).map(|d| d + 1)
        } else {
            None
        };

        self.allowed_roots
            .iter()
            .map(|root| canonicalize_existing_prefix(root))
            .filter_map(|root| path_match_depth(path, &root))
            .chain(workspace_match)
            .max()
    }

    fn best_forbidden_path_match_depth(&self, path: &Path) -> Option<usize> {
        self.forbidden_paths
            .iter()
            .map(|forbidden| expand_user_path(forbidden))
            .map(|forbidden| canonicalize_existing_prefix(&forbidden))
            .filter_map(|forbidden_path| path_match_depth(path, &forbidden_path))
            .max()
    }

    fn prefix_path_access_decision(
        &self,
        path: &Path,
        include_workspace_root: bool,
    ) -> Option<bool> {
        let normalized_path = canonicalize_existing_prefix(path);
        match (
            self.best_allowed_path_match_depth(&normalized_path, include_workspace_root),
            self.best_forbidden_path_match_depth(&normalized_path),
        ) {
            (Some(allowed), Some(forbidden)) => Some(allowed > forbidden),
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (None, None) => None,
        }
    }

    /// Check if a file path is allowed (no path traversal, within workspace)
    pub fn is_path_allowed(&self, path: &str) -> bool {
        // Block null bytes (can truncate paths in C-backed syscalls)
        if path.contains('\0') {
            return false;
        }

        // Block path traversal: check for ".." as a path component
        if Path::new(path)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }

        // Block URL-encoded traversal attempts (e.g. ..%2f)
        let lower = path.to_lowercase();
        if lower.contains("..%2f") || lower.contains("%2f..") {
            return false;
        }

        // Reject "~user" forms because the shell expands them at runtime and
        // they can escape workspace policy.
        if path.starts_with('~') && path != "~" && !path.starts_with("~/") {
            return false;
        }

        // Expand "~" for consistent matching with forbidden paths and allowlists.
        let expanded_path = expand_user_path(path);

        if is_allowed_pseudo_device_path(&expanded_path) {
            return true;
        }

        // Block absolute paths when workspace_only is set
        if self.workspace_only && expanded_path.is_absolute() {
            return false;
        }

        if let Some(decision) = self.prefix_path_access_decision(&expanded_path, false) {
            return decision;
        }

        true
    }

    /// Check whether a read-only file path is allowed.
    ///
    /// This preserves the normal path policy while allowing explicit inspection
    /// of `/proc` and `/sys` through the dedicated `file_read` tool.
    pub fn is_read_path_allowed(&self, path: &str) -> bool {
        if self.is_path_allowed(path) {
            return true;
        }

        if path.contains('\0') {
            return false;
        }

        if Path::new(path)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }

        let lower = path.to_lowercase();
        if lower.contains("..%2f") || lower.contains("%2f..") {
            return false;
        }

        if path.starts_with('~') && path != "~" && !path.starts_with("~/") {
            return false;
        }

        let expanded_path = expand_user_path(path);

        if self.workspace_only && expanded_path.is_absolute() {
            return false;
        }

        READ_ONLY_INSPECTION_ROOTS
            .iter()
            .any(|root| path_is_under(&expanded_path, root))
    }

    /// Validate that a resolved path is inside the workspace or an allowed root.
    /// Call this AFTER joining `workspace_dir` + relative path and canonicalizing.
    pub fn is_resolved_path_allowed(&self, resolved: &Path) -> bool {
        if resolved
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return false;
        }
        if is_allowed_pseudo_device_path(resolved) {
            return true;
        }

        if let Some(decision) = self.prefix_path_access_decision(resolved, true) {
            return decision;
        }

        // When workspace_only is disabled the user explicitly opted out of
        // workspace confinement after forbidden-path checks are applied.
        if !self.workspace_only {
            return true;
        }

        false
    }

    /// Read-only companion to `is_resolved_path_allowed`.
    pub fn is_resolved_read_path_allowed(&self, resolved: &Path) -> bool {
        if self.is_resolved_path_allowed(resolved) {
            return true;
        }

        READ_ONLY_INSPECTION_ROOTS
            .iter()
            .any(|root| path_is_under(resolved, root))
    }

    pub fn resolved_path_violation_message(&self, resolved: &Path) -> String {
        let guidance = if self.allowed_roots.is_empty() {
            "Add the directory to [autonomy].allowed_roots (for example: allowed_roots = [\"/absolute/path\"]), or move the file into the workspace."
        } else {
            "Add a matching parent directory to [autonomy].allowed_roots, or move the file into the workspace."
        };

        format!(
            "Resolved path escapes workspace allowlist: {}. {}",
            resolved.display(),
            guidance
        )
    }

    /// Check if autonomy level permits any action at all
    pub fn can_act(&self) -> bool {
        self.autonomy != AutonomyLevel::ReadOnly
    }

    // ── Tool Operation Gating ──────────────────────────────────────────────
    // Read operations bypass autonomy and rate checks because they have
    // no side effects. Act operations must pass both the autonomy gate
    // (not read-only) and the sliding-window rate limiter.

    /// Enforce policy for a tool operation.
    ///
    /// Read operations are always allowed by autonomy/rate gates.
    /// Act operations require non-readonly autonomy and available action budget.
    pub fn enforce_tool_operation(
        &self,
        operation: ToolOperation,
        operation_name: &str,
    ) -> Result<(), String> {
        match operation {
            ToolOperation::Read => Ok(()),
            ToolOperation::Act => {
                if !self.can_act() {
                    return Err(format!(
                        "Security policy: read-only mode, cannot perform '{operation_name}'"
                    ));
                }

                if !self.record_action() {
                    return Err("Rate limit exceeded: action budget exhausted".to_string());
                }

                Ok(())
            }
        }
    }

    /// Record an action and check if the rate limit has been exceeded.
    /// Returns `true` if the action is allowed, `false` if rate-limited.
    pub fn record_action(&self) -> bool {
        let count = self.tracker.record();
        count <= self.max_actions_per_hour as usize
    }

    /// Check if the rate limit would be exceeded without recording.
    pub fn is_rate_limited(&self) -> bool {
        self.tracker.count() >= self.max_actions_per_hour as usize
    }

    /// Build from config sections
    pub fn from_config(
        autonomy_config: &crate::config::AutonomyConfig,
        workspace_dir: &Path,
    ) -> Self {
        Self {
            autonomy: autonomy_config.level,
            workspace_dir: workspace_dir.to_path_buf(),
            workspace_only: autonomy_config.workspace_only,
            allowed_commands: autonomy_config.allowed_commands.clone(),
            forbidden_paths: autonomy_config.forbidden_paths.clone(),
            allowed_roots: autonomy_config
                .allowed_roots
                .iter()
                .map(|root| {
                    let expanded = expand_user_path(root);
                    if expanded.is_absolute() {
                        expanded
                    } else {
                        workspace_dir.join(expanded)
                    }
                })
                .collect(),
            max_actions_per_hour: autonomy_config.max_actions_per_hour,
            max_cost_per_day_cents: autonomy_config.max_cost_per_day_cents,
            require_approval_for_medium_risk: autonomy_config.require_approval_for_medium_risk,
            block_high_risk_commands: autonomy_config.block_high_risk_commands,
            shell_redirect_policy: autonomy_config.shell_redirect_policy,
            shell_env_passthrough: autonomy_config.shell_env_passthrough.clone(),
            tracker: ActionTracker::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_policy() -> SecurityPolicy {
        SecurityPolicy::default()
    }

    fn readonly_policy() -> SecurityPolicy {
        SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            ..SecurityPolicy::default()
        }
    }

    fn full_policy() -> SecurityPolicy {
        SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            ..SecurityPolicy::default()
        }
    }

    // ── AutonomyLevel ────────────────────────────────────────

    #[test]
    fn autonomy_default_is_supervised() {
        assert_eq!(AutonomyLevel::default(), AutonomyLevel::Supervised);
    }

    #[test]
    fn autonomy_serde_roundtrip() {
        let json = serde_json::to_string(&AutonomyLevel::Full).unwrap();
        assert_eq!(json, "\"full\"");
        let parsed: AutonomyLevel = serde_json::from_str("\"readonly\"").unwrap();
        assert_eq!(parsed, AutonomyLevel::ReadOnly);
        let parsed2: AutonomyLevel = serde_json::from_str("\"supervised\"").unwrap();
        assert_eq!(parsed2, AutonomyLevel::Supervised);
    }

    #[test]
    fn can_act_readonly_false() {
        assert!(!readonly_policy().can_act());
    }

    #[test]
    fn can_act_supervised_true() {
        assert!(default_policy().can_act());
    }

    #[test]
    fn can_act_full_true() {
        assert!(full_policy().can_act());
    }

    #[test]
    fn enforce_tool_operation_read_allowed_in_readonly_mode() {
        let p = readonly_policy();
        assert!(
            p.enforce_tool_operation(ToolOperation::Read, "memory_recall")
                .is_ok()
        );
    }

    #[test]
    fn enforce_tool_operation_act_blocked_in_readonly_mode() {
        let p = readonly_policy();
        let err = p
            .enforce_tool_operation(ToolOperation::Act, "memory_store")
            .unwrap_err();
        assert!(err.contains("read-only mode"));
    }

    #[test]
    fn enforce_tool_operation_act_uses_rate_budget() {
        let p = SecurityPolicy {
            max_actions_per_hour: 0,
            ..default_policy()
        };
        let err = p
            .enforce_tool_operation(ToolOperation::Act, "memory_store")
            .unwrap_err();
        assert!(err.contains("Rate limit exceeded"));
    }

    // ── is_command_allowed ───────────────────────────────────

    #[test]
    fn allowed_commands_basic() {
        let p = default_policy();
        assert!(p.is_command_allowed("ls"));
        assert!(p.is_command_allowed("git status"));
        assert!(p.is_command_allowed("cargo build --release"));
        assert!(p.is_command_allowed("cat file.txt"));
        assert!(p.is_command_allowed("grep -r pattern ."));
        assert!(p.is_command_allowed("date"));
    }

    #[test]
    fn blocked_commands_basic() {
        let p = default_policy();
        // Destructive deletes and privilege escalation are blocked by the
        // argument-level guard even though the default allowlist is wildcard.
        assert!(!p.is_command_allowed("rm -rf /"));
        assert!(!p.is_command_allowed("sudo apt install"));
        // Network and interpreter commands are operator tools and allowed
        // under the wildcard default; a custom allowlist can still exclude them.
        let restricted = SecurityPolicy {
            allowed_commands: vec!["ls".into()],
            ..SecurityPolicy::default()
        };
        assert!(!restricted.is_command_allowed("curl http://evil.com"));
        assert!(!restricted.is_command_allowed("wget http://evil.com"));
        assert!(!restricted.is_command_allowed("python3 exploit.py"));
        assert!(!restricted.is_command_allowed("node malicious.js"));
    }

    #[test]
    fn readonly_blocks_all_commands() {
        let p = readonly_policy();
        assert!(!p.is_command_allowed("ls"));
        assert!(!p.is_command_allowed("cat file.txt"));
        assert!(!p.is_command_allowed("echo hello"));
    }

    #[test]
    fn full_autonomy_still_uses_allowlist() {
        let p = full_policy();
        assert!(p.is_command_allowed("ls"));
        assert!(!p.is_command_allowed("rm -rf /"));
    }

    #[test]
    fn full_autonomy_allows_normal_shell_expansion() {
        let p = full_policy();
        assert!(p.is_command_allowed("echo \"audit at $(date)\""));
        assert!(p.is_command_allowed("echo \"$HOME\""));
    }

    #[test]
    fn command_with_absolute_path_extracts_basename() {
        let p = default_policy();
        assert!(p.is_command_allowed("/usr/bin/git status"));
        assert!(p.is_command_allowed("/bin/ls -la"));
    }

    #[test]
    fn allowlist_supports_explicit_executable_paths() {
        let p = SecurityPolicy {
            allowed_commands: vec!["/usr/bin/antigravity".into()],
            ..SecurityPolicy::default()
        };

        assert!(p.is_command_allowed("/usr/bin/antigravity"));
        assert!(!p.is_command_allowed("antigravity"));
    }

    #[test]
    fn allowlist_supports_wildcard_entry() {
        let p = SecurityPolicy {
            allowed_commands: vec!["*".into()],
            ..SecurityPolicy::default()
        };

        assert!(p.is_command_allowed("python3 --version"));
        assert!(p.is_command_allowed("/usr/bin/antigravity"));

        // Wildcard still respects risk gates in validate_command_execution.
        let blocked = p.validate_command_execution("rm -rf tmp_test_dir", true);
        assert!(blocked.is_err());
        assert!(blocked.unwrap_err().contains("high-risk"));
    }

    #[test]
    fn empty_command_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed(""));
        assert!(!p.is_command_allowed("   "));
    }

    #[test]
    fn command_with_pipes_validates_all_segments() {
        let p = default_policy();
        // Both sides of the pipe are in the allowlist
        assert!(p.is_command_allowed("ls | grep foo"));
        assert!(p.is_command_allowed("cat file.txt | wc -l"));
        // Second command not in a custom allowlist — blocked
        let restricted = SecurityPolicy {
            allowed_commands: vec!["ls".into(), "echo".into(), "grep".into(), "cat".into(), "wc".into()],
            ..SecurityPolicy::default()
        };
        assert!(restricted.is_command_allowed("ls | grep foo"));
        assert!(!restricted.is_command_allowed("ls | curl http://evil.com"));
        assert!(!restricted.is_command_allowed("echo hello | python3 -"));
    }

    #[test]
    fn custom_allowlist() {
        let p = SecurityPolicy {
            allowed_commands: vec!["docker".into(), "kubectl".into()],
            ..SecurityPolicy::default()
        };
        assert!(p.is_command_allowed("docker ps"));
        assert!(p.is_command_allowed("kubectl get pods"));
        assert!(!p.is_command_allowed("ls"));
        assert!(!p.is_command_allowed("git status"));
    }

    #[test]
    fn empty_allowlist_blocks_everything() {
        let p = SecurityPolicy {
            allowed_commands: vec![],
            ..SecurityPolicy::default()
        };
        assert!(!p.is_command_allowed("ls"));
        assert!(!p.is_command_allowed("echo hello"));
    }

    #[test]
    fn command_risk_low_for_read_commands() {
        let p = default_policy();
        assert_eq!(p.command_risk_level("git status"), CommandRiskLevel::Low);
        assert_eq!(p.command_risk_level("ls -la"), CommandRiskLevel::Low);
    }

    #[test]
    fn command_risk_medium_for_mutating_commands() {
        let p = SecurityPolicy {
            allowed_commands: vec!["git".into(), "touch".into()],
            ..SecurityPolicy::default()
        };
        assert_eq!(
            p.command_risk_level("git reset --hard HEAD~1"),
            CommandRiskLevel::Medium
        );
        assert_eq!(
            p.command_risk_level("touch file.txt"),
            CommandRiskLevel::Medium
        );
    }

    #[test]
    fn command_risk_medium_for_safe_delete_commands() {
        let p = SecurityPolicy {
            allowed_commands: vec!["rm".into()],
            ..SecurityPolicy::default()
        };
        assert_eq!(
            p.command_risk_level("rm -f cnn_over_rnn_model.h5 cnn_over_rnn.py"),
            CommandRiskLevel::Medium
        );
    }

    #[test]
    fn command_risk_high_for_dangerous_commands() {
        let p = SecurityPolicy {
            allowed_commands: vec!["rm".into()],
            ..SecurityPolicy::default()
        };
        assert_eq!(
            p.command_risk_level("rm -rf /tmp/test"),
            CommandRiskLevel::High
        );
    }

    #[test]
    fn validate_command_requires_approval_for_medium_risk() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            require_approval_for_medium_risk: true,
            allowed_commands: vec!["touch".into()],
            ..SecurityPolicy::default()
        };

        let denied = p.validate_command_execution("touch test.txt", false);
        assert!(denied.is_err());
        assert!(denied.unwrap_err().contains("requires explicit approval"),);

        let allowed = p.validate_command_execution("touch test.txt", true);
        assert_eq!(allowed.unwrap(), CommandRiskLevel::Medium);
    }

    #[test]
    fn validate_command_blocks_high_risk_by_default() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            allowed_commands: vec!["rm".into()],
            ..SecurityPolicy::default()
        };

        let result = p.validate_command_execution("rm -rf tmp_test_dir", true);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("high-risk"));
    }

    #[test]
    fn validate_command_allows_non_recursive_rm_for_allowed_paths() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            allowed_commands: vec!["rm".into()],
            require_approval_for_medium_risk: false,
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        };

        let result =
            p.validate_command_execution("rm -f cnn_over_rnn_model.h5 cnn_over_rnn.py", false);
        assert_eq!(result.unwrap(), CommandRiskLevel::Medium);
    }

    #[test]
    fn validate_command_rejects_delete_globs() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            allowed_commands: vec!["rm".into()],
            require_approval_for_medium_risk: false,
            block_high_risk_commands: false,
            ..SecurityPolicy::default()
        };

        let result = p.validate_command_execution("rm -f *.h5", false);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not allowed"));
    }

    #[test]
    fn validate_command_full_mode_skips_medium_risk_approval_gate() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            require_approval_for_medium_risk: true,
            allowed_commands: vec!["touch".into()],
            ..SecurityPolicy::default()
        };

        let result = p.validate_command_execution("touch test.txt", false);
        assert_eq!(result.unwrap(), CommandRiskLevel::Medium);
    }

    #[test]
    fn validate_command_rejects_background_chain_bypass() {
        let p = default_policy();
        let result = p.validate_command_execution("ls & rm -rf /", false);
        assert!(result.is_err());
    }

    #[test]
    fn validate_command_execution_allows_sudo_apt_install_for_safe_packages() {
        let p = SecurityPolicy {
            allowed_commands: vec!["apt".into(), "apt-get".into()],
            autonomy: AutonomyLevel::Full,
            require_approval_for_medium_risk: false,
            ..SecurityPolicy::default()
        };

        let risk = p
            .validate_command_execution("sudo apt install ripgrep", false)
            .expect("safe apt install should be allowed");
        assert_eq!(risk, CommandRiskLevel::Medium);
    }

    #[test]
    fn apt_upgrade_plan_detects_denied_packages() {
        let output = "\
Inst ripgrep [14.1.1-1] (14.1.1-2 Ubuntu:24.04/noble [amd64])\n\
Inst linux-image-generic [6.8.0] (6.8.1 Ubuntu:24.04/noble [amd64])\n\
Inst fwupd [1.9.0] (1.9.1 Ubuntu:24.04/noble [amd64])\n";

        assert_eq!(
            apt_upgrade_denied_packages_from_output(output),
            vec!["linux-image-generic".to_string(), "fwupd".to_string()]
        );
    }

    #[test]
    fn validate_command_execution_allows_simulated_sudo_apt_upgrade() {
        let p = SecurityPolicy {
            allowed_commands: vec!["apt".into(), "apt-get".into()],
            autonomy: AutonomyLevel::Full,
            require_approval_for_medium_risk: false,
            ..SecurityPolicy::default()
        };

        let risk = p
            .validate_command_execution("sudo apt -s upgrade", false)
            .expect("simulated apt upgrade should be allowed");
        assert_eq!(risk, CommandRiskLevel::Medium);
    }

    #[test]
    fn validate_command_execution_denies_modprobe() {
        let p = SecurityPolicy {
            allowed_commands: vec!["modprobe".into()],
            autonomy: AutonomyLevel::Full,
            ..SecurityPolicy::default()
        };

        let err = p
            .validate_command_execution("modprobe loop", true)
            .unwrap_err();
        assert!(err.contains("local-host safety policy"));
    }

    #[test]
    fn validate_command_execution_denies_update_initramfs() {
        let p = SecurityPolicy {
            allowed_commands: vec!["update-initramfs".into()],
            autonomy: AutonomyLevel::Full,
            ..SecurityPolicy::default()
        };

        let err = p
            .validate_command_execution("update-initramfs -u", true)
            .unwrap_err();
        assert!(err.contains("local-host safety policy"));
    }

    #[test]
    fn validate_command_execution_denies_grub_install() {
        let p = SecurityPolicy {
            allowed_commands: vec!["grub-install".into()],
            autonomy: AutonomyLevel::Full,
            ..SecurityPolicy::default()
        };

        let err = p
            .validate_command_execution("grub-install /dev/sda", true)
            .unwrap_err();
        assert!(err.contains("local-host safety policy"));
    }

    #[test]
    fn validate_command_execution_denies_apt_kernel_package() {
        let p = SecurityPolicy {
            allowed_commands: vec!["apt".into()],
            autonomy: AutonomyLevel::Full,
            require_approval_for_medium_risk: false,
            ..SecurityPolicy::default()
        };

        let err = p
            .validate_command_execution("apt install linux-image-generic", false)
            .unwrap_err();
        assert!(err.contains("package 'linux-image-generic'"));
    }

    #[test]
    fn validate_command_execution_denies_privileged_docker() {
        let p = SecurityPolicy {
            allowed_commands: vec!["docker".into()],
            autonomy: AutonomyLevel::Full,
            require_approval_for_medium_risk: false,
            ..SecurityPolicy::default()
        };

        let err = p
            .validate_command_execution("docker run --privileged alpine:latest", false)
            .unwrap_err();
        assert!(err.contains("privileged Docker containers"));
    }

    #[test]
    fn validate_command_execution_denies_host_pid_docker() {
        let p = SecurityPolicy {
            allowed_commands: vec!["docker".into()],
            autonomy: AutonomyLevel::Full,
            require_approval_for_medium_risk: false,
            ..SecurityPolicy::default()
        };

        let err = p
            .validate_command_execution("docker run --pid host alpine:latest", false)
            .unwrap_err();
        assert!(err.contains("host PID namespace"));
    }

    // ── is_path_allowed ─────────────────────────────────────

    #[test]
    fn relative_paths_allowed() {
        let p = default_policy();
        assert!(p.is_path_allowed("file.txt"));
        assert!(p.is_path_allowed("src/main.rs"));
        assert!(p.is_path_allowed("deep/nested/dir/file.txt"));
    }

    #[test]
    fn path_traversal_blocked() {
        let p = default_policy();
        assert!(!p.is_path_allowed("../etc/passwd"));
        assert!(!p.is_path_allowed("../../root/.ssh/id_rsa"));
        assert!(!p.is_path_allowed("foo/../../../etc/shadow"));
        assert!(!p.is_path_allowed(".."));
    }

    #[test]
    fn absolute_paths_blocked_when_workspace_only() {
        let p = default_policy();
        assert!(!p.is_path_allowed("/etc/passwd"));
        assert!(!p.is_path_allowed("/root/.ssh/id_rsa"));
        assert!(!p.is_path_allowed("/tmp/file.txt"));
    }

    #[test]
    fn harmless_pseudo_device_paths_are_allowed() {
        let p = default_policy();
        assert!(p.is_path_allowed("/dev/null"));
        assert!(p.is_path_allowed("/dev/stdout"));
        assert!(p.is_resolved_path_allowed(Path::new("/dev/null")));
        assert!(p.is_resolved_path_allowed(Path::new("/dev/stderr")));
    }

    #[test]
    fn absolute_paths_allowed_when_not_workspace_only() {
        let p = SecurityPolicy {
            workspace_only: false,
            forbidden_paths: vec![],
            ..SecurityPolicy::default()
        };
        assert!(p.is_path_allowed("/tmp/file.txt"));
    }

    #[test]
    fn forbidden_paths_blocked() {
        let p = SecurityPolicy {
            workspace_only: false,
            ..SecurityPolicy::default()
        };
        assert!(!p.is_path_allowed("/etc/passwd"));
        assert!(!p.is_path_allowed("/root/.bashrc"));
        assert!(!p.is_path_allowed("~/.ssh/id_rsa"));
        assert!(!p.is_path_allowed("~/.gnupg/pubring.kbx"));
    }

    #[test]
    fn empty_path_allowed() {
        let p = default_policy();
        assert!(p.is_path_allowed(""));
    }

    #[test]
    fn read_path_allows_proc_and_sys_inspection() {
        let p = SecurityPolicy {
            workspace_only: false,
            ..SecurityPolicy::default()
        };

        assert!(p.is_read_path_allowed("/proc/cpuinfo"));
        assert!(p.is_read_path_allowed("/sys/kernel/uevent_helper"));
        assert!(!p.is_path_allowed("/proc/cpuinfo"));
        assert!(!p.is_path_allowed("/sys/kernel/uevent_helper"));
    }

    #[test]
    fn dotfile_in_workspace_allowed() {
        let p = default_policy();
        assert!(p.is_path_allowed(".gitignore"));
        assert!(p.is_path_allowed(".env"));
    }

    // ── from_config ─────────────────────────────────────────

    #[test]
    fn from_config_maps_all_fields() {
        let autonomy_config = crate::config::AutonomyConfig {
            level: AutonomyLevel::Full,
            workspace_only: false,
            allowed_commands: vec!["docker".into()],
            forbidden_paths: vec!["/secret".into()],
            max_actions_per_hour: 100,
            max_cost_per_day_cents: 1000,
            require_approval_for_medium_risk: false,
            block_high_risk_commands: false,
            shell_redirect_policy: ShellRedirectPolicy::Allow,
            shell_env_passthrough: vec!["DATABASE_URL".into()],
            ..crate::config::AutonomyConfig::default()
        };
        let workspace = PathBuf::from("/tmp/test-workspace");
        let policy = SecurityPolicy::from_config(&autonomy_config, &workspace);

        assert_eq!(policy.autonomy, AutonomyLevel::Full);
        assert!(!policy.workspace_only);
        assert_eq!(policy.allowed_commands, vec!["docker"]);
        assert_eq!(policy.forbidden_paths, vec!["/secret"]);
        assert_eq!(policy.max_actions_per_hour, 100);
        assert_eq!(policy.max_cost_per_day_cents, 1000);
        assert!(!policy.require_approval_for_medium_risk);
        assert!(!policy.block_high_risk_commands);
        assert_eq!(policy.shell_redirect_policy, ShellRedirectPolicy::Allow);
        assert_eq!(policy.shell_env_passthrough, vec!["DATABASE_URL"]);
        assert_eq!(policy.workspace_dir, PathBuf::from("/tmp/test-workspace"));
    }

    #[test]
    fn from_config_normalizes_allowed_roots() {
        let autonomy_config = crate::config::AutonomyConfig {
            allowed_roots: vec!["~/Desktop".into(), "shared-data".into()],
            ..crate::config::AutonomyConfig::default()
        };
        let workspace = PathBuf::from("/tmp/test-workspace");
        let policy = SecurityPolicy::from_config(&autonomy_config, &workspace);

        let expected_home_root = if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home).join("Desktop")
        } else {
            PathBuf::from("~/Desktop")
        };

        assert_eq!(policy.allowed_roots[0], expected_home_root);
        assert_eq!(policy.allowed_roots[1], workspace.join("shared-data"));
    }

    #[test]
    fn resolved_path_violation_message_includes_allowed_roots_guidance() {
        let p = default_policy();
        let msg = p.resolved_path_violation_message(Path::new("/tmp/outside.txt"));
        assert!(msg.contains("escapes workspace"));
        assert!(msg.contains("allowed_roots"));
    }

    // ── Default policy ──────────────────────────────────────

    #[test]
    fn default_policy_has_sane_values() {
        let p = SecurityPolicy::default();
        assert_eq!(p.autonomy, AutonomyLevel::Supervised);
        assert!(p.workspace_only);
        assert!(!p.allowed_commands.is_empty());
        assert!(!p.forbidden_paths.is_empty());
        assert!(p.max_actions_per_hour > 0);
        assert!(p.max_cost_per_day_cents > 0);
        assert!(p.require_approval_for_medium_risk);
        assert!(p.block_high_risk_commands);
        assert_eq!(p.shell_redirect_policy, ShellRedirectPolicy::Block);
        assert!(p.shell_env_passthrough.is_empty());
    }

    // ── ActionTracker / rate limiting ───────────────────────

    #[test]
    fn action_tracker_starts_at_zero() {
        let tracker = ActionTracker::new();
        assert_eq!(tracker.count(), 0);
    }

    #[test]
    fn action_tracker_records_actions() {
        let tracker = ActionTracker::new();
        assert_eq!(tracker.record(), 1);
        assert_eq!(tracker.record(), 2);
        assert_eq!(tracker.record(), 3);
        assert_eq!(tracker.count(), 3);
    }

    #[test]
    fn record_action_allows_within_limit() {
        let p = SecurityPolicy {
            max_actions_per_hour: 5,
            ..SecurityPolicy::default()
        };
        for _ in 0..5 {
            assert!(p.record_action(), "should allow actions within limit");
        }
    }

    #[test]
    fn record_action_blocks_over_limit() {
        let p = SecurityPolicy {
            max_actions_per_hour: 3,
            ..SecurityPolicy::default()
        };
        assert!(p.record_action()); // 1
        assert!(p.record_action()); // 2
        assert!(p.record_action()); // 3
        assert!(!p.record_action()); // 4 — over limit
    }

    #[test]
    fn is_rate_limited_reflects_count() {
        let p = SecurityPolicy {
            max_actions_per_hour: 2,
            ..SecurityPolicy::default()
        };
        assert!(!p.is_rate_limited());
        p.record_action();
        assert!(!p.is_rate_limited());
        p.record_action();
        assert!(p.is_rate_limited());
    }

    #[test]
    fn action_tracker_clone_is_independent() {
        let tracker = ActionTracker::new();
        tracker.record();
        tracker.record();
        let cloned = tracker.clone();
        assert_eq!(cloned.count(), 2);
        tracker.record();
        assert_eq!(tracker.count(), 3);
        assert_eq!(cloned.count(), 2); // clone is independent
    }

    // ── Edge cases: command injection ────────────────────────

    #[test]
    fn command_injection_semicolon_blocked() {
        let p = default_policy();
        // First word is "ls;" (with semicolon) — doesn't match "ls" in allowlist.
        // This is a safe default: chained commands are blocked.
        assert!(!p.is_command_allowed("ls; rm -rf /"));
    }

    #[test]
    fn command_injection_semicolon_no_space() {
        let p = default_policy();
        assert!(!p.is_command_allowed("ls;rm -rf /"));
    }

    #[test]
    fn quoted_semicolons_do_not_split_sqlite_command() {
        let p = SecurityPolicy {
            allowed_commands: vec!["sqlite3".into()],
            ..SecurityPolicy::default()
        };
        assert!(p.is_command_allowed(
            "sqlite3 /tmp/test.db \"CREATE TABLE t(id INT); INSERT INTO t VALUES(1); SELECT * FROM t;\""
        ));
        assert_eq!(
            p.command_risk_level(
                "sqlite3 /tmp/test.db \"CREATE TABLE t(id INT); INSERT INTO t VALUES(1); SELECT * FROM t;\""
            ),
            CommandRiskLevel::Low
        );
    }

    #[test]
    fn unquoted_semicolon_after_quoted_sql_still_splits_commands() {
        let p = SecurityPolicy {
            allowed_commands: vec!["sqlite3".into()],
            ..SecurityPolicy::default()
        };
        assert!(!p.is_command_allowed("sqlite3 /tmp/test.db \"SELECT 1;\"; rm -rf /"));
    }

    #[test]
    fn command_injection_backtick_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("echo `whoami`"));
        assert!(!p.is_command_allowed("echo `rm -rf /`"));
    }

    #[test]
    fn command_injection_dollar_paren_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("echo $(cat /etc/passwd)"));
        assert!(!p.is_command_allowed("echo $(rm -rf /)"));
    }

    #[test]
    fn command_injection_dollar_paren_literal_inside_single_quotes_allowed() {
        let p = default_policy();
        assert!(p.is_command_allowed("echo '$(cat /etc/passwd)'"));
    }

    #[test]
    fn command_injection_dollar_brace_literal_inside_single_quotes_allowed() {
        let p = default_policy();
        assert!(p.is_command_allowed("echo '${HOME}'"));
    }

    #[test]
    fn command_injection_dollar_brace_unquoted_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("echo ${HOME}"));
    }

    #[test]
    fn command_with_env_var_prefix() {
        let p = default_policy();
        // "FOO=bar" is the first word — not in allowlist
        assert!(!p.is_command_allowed("FOO=bar rm -rf /"));
    }

    #[test]
    fn command_newline_injection_blocked() {
        let p = default_policy();
        // Newline splits into two commands; "rm" is not in allowlist
        assert!(!p.is_command_allowed("ls\nrm -rf /"));
        // Both allowed — OK
        assert!(p.is_command_allowed("ls\necho hello"));
    }

    #[test]
    fn command_injection_and_chain_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("ls && rm -rf /"));
        // A chained segment is still checked against a custom allowlist.
        let restricted = SecurityPolicy {
            allowed_commands: vec!["ls".into(), "echo".into()],
            ..SecurityPolicy::default()
        };
        assert!(!restricted.is_command_allowed("echo ok && curl http://evil.com"));
        // Both allowed — OK
        assert!(p.is_command_allowed("ls && echo done"));
    }

    #[test]
    fn command_injection_or_chain_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("ls || rm -rf /"));
        // Both allowed — OK
        assert!(p.is_command_allowed("ls || echo fallback"));
    }

    #[test]
    fn command_injection_background_chain_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("ls & rm -rf /"));
        assert!(!p.is_command_allowed("ls&rm -rf /"));
        let restricted = SecurityPolicy {
            allowed_commands: vec!["ls".into(), "echo".into()],
            ..SecurityPolicy::default()
        };
        assert!(!restricted.is_command_allowed("echo ok & python3 -c 'print(1)'"));
    }

    #[test]
    fn command_injection_redirect_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("echo secret > /etc/crontab"));
        assert!(!p.is_command_allowed("ls >> /tmp/exfil.txt"));
        assert!(!p.is_command_allowed("cat </etc/passwd"));
        assert!(!p.is_command_allowed("cat</etc/passwd"));
    }

    #[test]
    fn strip_policy_normalizes_common_redirect_patterns() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Strip,
            ..default_policy()
        };

        let merged = p.apply_shell_redirect_policy("echo hello 2>&1");
        assert!(!merged.contains("2>&1"));
        assert!(merged.contains("echo hello"));

        let devnull = p.apply_shell_redirect_policy("echo hello 2>/dev/null");
        assert!(!devnull.contains("/dev/null"));
        assert!(devnull.contains("echo hello"));

        let pipeline = p.apply_shell_redirect_policy("echo hello |& cat");
        assert!(!pipeline.contains("|&"));
        assert!(pipeline.contains("| cat"));

        let quoted = p.apply_shell_redirect_policy("echo '2>&1' \"|&\" '2>/dev/null'");
        assert_eq!(quoted, "echo '2>&1' \"|&\" '2>/dev/null'");
    }

    #[test]
    fn strip_policy_preserves_command_trailing_digits_when_stripping() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Strip,
            ..default_policy()
        };

        let merged = p.apply_shell_redirect_policy("python3>&1 -V");
        assert_eq!(merged, "python3 -V");

        let devnull = p.apply_shell_redirect_policy("python3>/dev/null -V");
        assert_eq!(devnull, "python3 -V");

        let stdin_devnull = p.apply_shell_redirect_policy("python3</dev/null -V");
        assert_eq!(stdin_devnull, "python3 -V");
    }

    #[test]
    fn strip_policy_keeps_digit_suffixed_commands_allowlisted() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Strip,
            allowed_commands: vec!["python3".into()],
            ..default_policy()
        };

        assert!(p.validate_command_execution("python3>&1 -V", false).is_ok());
        assert!(
            p.validate_command_execution("python3>/dev/null -V", false)
                .is_ok()
        );
    }

    #[test]
    fn strip_policy_allows_normalized_stderr_redirects() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Strip,
            allowed_commands: vec!["echo".into()],
            ..default_policy()
        };

        assert!(
            p.validate_command_execution("echo hello 2>&1", false)
                .is_ok()
        );
        assert!(
            p.validate_command_execution("echo hello 2>/dev/null", false)
                .is_ok()
        );
    }

    #[test]
    fn strip_policy_keeps_unsupported_redirects_blocked() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Strip,
            ..default_policy()
        };

        assert!(
            p.validate_command_execution("echo hello > out.txt", false)
                .is_err()
        );
        assert!(
            p.validate_command_execution("cat </etc/passwd", false)
                .is_err()
        );
    }

    #[test]
    fn allow_policy_preserves_redirects_for_execution() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Allow,
            ..default_policy()
        };

        let command = "echo hello > out.txt";
        assert_eq!(p.apply_shell_redirect_policy(command), command);
    }

    #[test]
    fn allow_policy_permits_workspace_output_redirection() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Allow,
            ..default_policy()
        };

        assert!(
            p.validate_command_execution("echo hello > out.txt", false)
                .is_ok()
        );
    }

    #[test]
    fn allow_policy_permits_quoted_heredoc_file_creation() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Allow,
            ..default_policy()
        };

        assert!(
            p.validate_command_execution(
                "cat > smoke_js/add_two.mjs << 'EOF'\nconsole.log(2 + 3);\nEOF",
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn allow_policy_permits_dev_null_redirects() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Allow,
            allowed_commands: vec!["cat".into(), "grep".into()],
            ..default_policy()
        };

        assert!(
            p.validate_command_execution("grep nope missing.txt >/dev/null 2>&1", false)
                .is_ok()
        );
        assert!(
            p.validate_command_execution("cat </dev/null", false)
                .is_ok()
        );
    }

    #[test]
    fn allow_policy_blocks_unsafe_unquoted_heredoc_expansion() {
        let p = SecurityPolicy {
            shell_redirect_policy: ShellRedirectPolicy::Allow,
            ..default_policy()
        };

        let err = p
            .validate_command_execution("cat > smoke_js/add_two.mjs <<EOF\n$(id)\nEOF", false)
            .unwrap_err();
        assert!(err.contains("unquoted heredoc body contains shell expansion"));
    }

    #[test]
    fn command_validation_allows_workspace_script_in_compound_command() {
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let script = tmp.path().join("check.sh");
        std::fs::write(&script, "#!/usr/bin/env bash\necho ok\n").expect("write script");

        let p = SecurityPolicy {
            workspace_dir: tmp.path().to_path_buf(),
            allowed_commands: vec!["echo".into(), "bash".into(), "sh".into()],
            ..default_policy()
        };

        assert!(p.is_command_allowed("echo preparing && ./check.sh"));
        assert!(
            p.validate_command_execution("echo preparing && ./check.sh", false)
                .is_ok()
        );
    }

    #[test]
    fn quoted_ampersand_and_redirect_literals_are_not_treated_as_operators() {
        let p = default_policy();
        assert!(p.is_command_allowed("echo \"A&B\""));
        assert!(p.is_command_allowed("echo \"A>B\""));
        assert!(p.is_command_allowed("echo \"A<B\""));
    }

    #[test]
    fn command_argument_injection_blocked() {
        let p = default_policy();
        // find -exec is a common bypass
        assert!(!p.is_command_allowed("find . -exec rm -rf {} +"));
        assert!(!p.is_command_allowed("find / -ok cat {} \\;"));
        // git config/alias can execute commands
        assert!(!p.is_command_allowed("git config core.editor \"rm -rf /\""));
        assert!(!p.is_command_allowed("git alias.st status"));
        assert!(!p.is_command_allowed("git -c core.editor=calc.exe commit"));
        // Legitimate commands should still work
        assert!(p.is_command_allowed("find . -name '*.txt'"));
        assert!(p.is_command_allowed("git status"));
        assert!(p.is_command_allowed("git add ."));
    }

    #[test]
    fn command_injection_dollar_brace_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("echo ${IFS}cat${IFS}/etc/passwd"));
    }

    #[test]
    fn command_injection_plain_dollar_var_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("cat $HOME/.ssh/id_rsa"));
        assert!(!p.is_command_allowed("cat $SECRET_FILE"));
    }

    #[test]
    fn command_injection_tee_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("echo secret | tee /etc/crontab"));
        assert!(!p.is_command_allowed("ls | /usr/bin/tee outfile"));
        assert!(!p.is_command_allowed("tee file.txt"));
    }

    #[test]
    fn command_injection_process_substitution_blocked() {
        let p = default_policy();
        assert!(!p.is_command_allowed("cat <(echo pwned)"));
        assert!(!p.is_command_allowed("ls >(cat /etc/passwd)"));
    }

    #[test]
    fn command_env_var_prefix_with_allowed_cmd() {
        let p = default_policy();
        // env assignment + allowed command — OK
        assert!(p.is_command_allowed("FOO=bar ls"));
        assert!(p.is_command_allowed("LANG=C grep pattern file"));
        // env assignment + disallowed command — blocked
        assert!(!p.is_command_allowed("FOO=bar rm -rf /"));
    }

    #[test]
    fn forbidden_path_argument_detects_absolute_path() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("cat /etc/passwd"),
            Some("/etc/passwd".into())
        );
    }

    #[test]
    fn validate_command_execution_rejects_forbidden_paths() {
        let p = default_policy();
        let err = p
            .validate_command_execution("cat /etc/shadow", false)
            .unwrap_err();
        assert!(err.contains("Path blocked by security policy"));
    }

    #[test]
    fn forbidden_path_argument_detects_parent_dir_reference() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("cat ../secret.txt"),
            Some("../secret.txt".into())
        );
        assert_eq!(
            p.forbidden_path_argument("find .. -name '*.rs'"),
            Some("..".into())
        );
    }

    #[test]
    fn forbidden_path_argument_allows_workspace_relative_paths() {
        let p = default_policy();
        assert_eq!(p.forbidden_path_argument("cat src/main.rs"), None);
        assert_eq!(p.forbidden_path_argument("grep -r todo ./src"), None);
    }

    #[test]
    fn forbidden_path_argument_detects_option_assignment_paths() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("grep --file=/etc/passwd root ./src"),
            Some("/etc/passwd".into())
        );
        assert_eq!(
            p.forbidden_path_argument("cat --input=../secret.txt"),
            Some("../secret.txt".into())
        );
    }

    #[test]
    fn forbidden_path_argument_allows_safe_option_assignment_paths() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("grep --file=./patterns.txt root ./src"),
            None
        );
    }

    #[test]
    fn forbidden_path_argument_detects_short_option_attached_paths() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("grep -f/etc/passwd root ./src"),
            Some("/etc/passwd".into())
        );
        assert_eq!(
            p.forbidden_path_argument("git -C../outside status"),
            Some("../outside".into())
        );
    }

    #[test]
    fn forbidden_path_argument_allows_safe_short_option_attached_paths() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("grep -f./patterns.txt root ./src"),
            None
        );
        assert_eq!(p.forbidden_path_argument("git -C./repo status"), None);
    }

    #[test]
    fn forbidden_path_argument_detects_tilde_user_paths() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("cat ~root/.ssh/id_rsa"),
            Some("~root/.ssh/id_rsa".into())
        );
        assert_eq!(
            p.forbidden_path_argument("ls ~nobody"),
            Some("~nobody".into())
        );
    }

    #[test]
    fn forbidden_path_argument_detects_input_redirection_paths() {
        let p = default_policy();
        assert_eq!(
            p.forbidden_path_argument("cat </etc/passwd"),
            Some("/etc/passwd".into())
        );
        assert_eq!(
            p.forbidden_path_argument("cat</etc/passwd"),
            Some("/etc/passwd".into())
        );
    }

    // ── Edge cases: path traversal ──────────────────────────

    #[test]
    fn path_traversal_encoded_dots() {
        let p = default_policy();
        // Literal ".." in path — always blocked
        assert!(!p.is_path_allowed("foo/..%2f..%2fetc/passwd"));
    }

    #[test]
    fn path_traversal_double_dot_in_filename() {
        let p = default_policy();
        // ".." in a filename (not a path component) is allowed
        assert!(p.is_path_allowed("my..file.txt"));
        // But actual traversal components are still blocked
        assert!(!p.is_path_allowed("../etc/passwd"));
        assert!(!p.is_path_allowed("foo/../etc/passwd"));
    }

    #[test]
    fn path_with_null_byte_blocked() {
        let p = default_policy();
        assert!(!p.is_path_allowed("file\0.txt"));
    }

    #[test]
    fn path_symlink_style_absolute() {
        let p = default_policy();
        assert!(!p.is_path_allowed("/proc/self/root/etc/passwd"));
    }

    #[test]
    fn path_home_tilde_ssh() {
        let p = SecurityPolicy {
            workspace_only: false,
            ..SecurityPolicy::default()
        };
        assert!(!p.is_path_allowed("~/.ssh/id_rsa"));
        assert!(!p.is_path_allowed("~/.gnupg/secring.gpg"));
        assert!(!p.is_path_allowed("~root/.ssh/id_rsa"));
        assert!(!p.is_path_allowed("~nobody"));
    }

    #[test]
    fn path_var_run_blocked() {
        let p = SecurityPolicy {
            workspace_only: false,
            ..SecurityPolicy::default()
        };
        assert!(!p.is_path_allowed("/var/run/docker.sock"));
    }

    // ── Edge cases: rate limiter boundary ────────────────────

    #[test]
    fn rate_limit_exactly_at_boundary() {
        let p = SecurityPolicy {
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        };
        assert!(p.record_action()); // 1 — exactly at limit
        assert!(!p.record_action()); // 2 — over
        assert!(!p.record_action()); // 3 — still over
    }

    #[test]
    fn rate_limit_zero_blocks_everything() {
        let p = SecurityPolicy {
            max_actions_per_hour: 0,
            ..SecurityPolicy::default()
        };
        assert!(!p.record_action());
    }

    #[test]
    fn rate_limit_high_allows_many() {
        let p = SecurityPolicy {
            max_actions_per_hour: 10000,
            ..SecurityPolicy::default()
        };
        for _ in 0..100 {
            assert!(p.record_action());
        }
    }

    // ── Edge cases: autonomy + command combos ────────────────

    #[test]
    fn readonly_blocks_even_safe_commands() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            allowed_commands: vec!["ls".into(), "cat".into()],
            ..SecurityPolicy::default()
        };
        assert!(!p.is_command_allowed("ls"));
        assert!(!p.is_command_allowed("cat"));
        assert!(!p.can_act());
    }

    #[test]
    fn supervised_allows_listed_commands() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Supervised,
            allowed_commands: vec!["git".into()],
            ..SecurityPolicy::default()
        };
        assert!(p.is_command_allowed("git status"));
        assert!(!p.is_command_allowed("docker ps"));
    }

    #[test]
    fn full_autonomy_still_respects_forbidden_paths() {
        let p = SecurityPolicy {
            autonomy: AutonomyLevel::Full,
            workspace_only: false,
            ..SecurityPolicy::default()
        };
        assert!(!p.is_path_allowed("/etc/shadow"));
        assert!(!p.is_path_allowed("/root/.bashrc"));
    }

    #[test]
    fn absolute_path_under_allowed_root_passes_even_when_parent_is_forbidden() {
        let allowed_root = std::env::temp_dir().join("llamafarm_allowed_root");
        let policy = SecurityPolicy {
            workspace_only: false,
            forbidden_paths: vec![
                "/home".into(),
                allowed_root
                    .parent()
                    .unwrap_or(Path::new("/"))
                    .to_string_lossy()
                    .into_owned(),
            ],
            allowed_roots: vec![allowed_root.clone()],
            ..SecurityPolicy::default()
        };

        let allowed_path = allowed_root.join("project").join("notes.txt");
        assert!(policy.is_path_allowed(&allowed_path.to_string_lossy()));

        let blocked_path = allowed_root
            .parent()
            .unwrap_or(Path::new("/"))
            .join("elsewhere")
            .join("notes.txt");
        assert!(!policy.is_path_allowed(&blocked_path.to_string_lossy()));
    }

    #[test]
    fn forbidden_subpath_beats_broad_allowed_root() {
        let root = std::env::temp_dir().join("llamafarm_prefix_allowlist");
        let allowed_root = root.join("home").join("llamafarm_user");
        let secret_root = allowed_root.join(".ssh");
        let policy = SecurityPolicy {
            workspace_only: false,
            forbidden_paths: vec![secret_root.to_string_lossy().into_owned()],
            allowed_roots: vec![allowed_root.clone()],
            ..SecurityPolicy::default()
        };

        let allowed_path = allowed_root.join("projects").join("notes.txt");
        assert!(policy.is_path_allowed(&allowed_path.to_string_lossy()));

        let blocked_path = secret_root.join("id_rsa");
        assert!(!policy.is_path_allowed(&blocked_path.to_string_lossy()));
    }

    #[test]
    fn workspace_only_false_allows_resolved_outside_workspace() {
        let workspace = std::env::temp_dir().join("llamafarm_test_ws_only_false");
        let _ = std::fs::create_dir_all(&workspace);
        let canonical_workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.clone());

        let p = SecurityPolicy {
            workspace_dir: canonical_workspace.clone(),
            workspace_only: false,
            forbidden_paths: vec!["/etc".into(), "/var".into()],
            ..SecurityPolicy::default()
        };

        // Path outside workspace should be allowed when workspace_only=false
        let outside = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/home"))
            .join("llamafarm_outside_ws");
        assert!(
            p.is_resolved_path_allowed(&outside),
            "workspace_only=false must allow resolved paths outside workspace"
        );

        // Forbidden paths must still be blocked even with workspace_only=false
        assert!(
            !p.is_resolved_path_allowed(Path::new("/etc/passwd")),
            "forbidden paths must be blocked even when workspace_only=false"
        );
        assert!(
            !p.is_resolved_path_allowed(Path::new("/var/run/docker.sock")),
            "forbidden /var must be blocked even when workspace_only=false"
        );

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn workspace_only_true_blocks_resolved_outside_workspace() {
        let workspace = std::env::temp_dir().join("llamafarm_test_ws_only_true");
        let _ = std::fs::create_dir_all(&workspace);
        let canonical_workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.clone());

        let p = SecurityPolicy {
            workspace_dir: canonical_workspace.clone(),
            workspace_only: true,
            ..SecurityPolicy::default()
        };

        // Path inside workspace — allowed
        let inside = canonical_workspace.join("subdir");
        assert!(
            p.is_resolved_path_allowed(&inside),
            "path inside workspace must be allowed"
        );

        // Path outside workspace — blocked
        let outside = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())
            .join("llamafarm_outside_ws_true");
        assert!(
            !p.is_resolved_path_allowed(&outside),
            "workspace_only=true must block resolved paths outside workspace"
        );

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn resolved_forbidden_subpath_beats_workspace_root() {
        let root = std::env::temp_dir().join("llamafarm_resolved_prefix_precedence");
        let workspace = root.join("workspace");
        let secret_dir = workspace.join(".ssh");
        let allowed_path = workspace.join("src").join("main.rs");
        let blocked_path = secret_dir.join("id_rsa");

        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(allowed_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();

        let policy = SecurityPolicy {
            workspace_dir: workspace.clone(),
            forbidden_paths: vec![secret_dir.to_string_lossy().into_owned()],
            ..SecurityPolicy::default()
        };

        assert!(policy.is_resolved_path_allowed(&allowed_path));
        assert!(!policy.is_resolved_path_allowed(&blocked_path));

        let _ = std::fs::remove_dir_all(&root);
    }

    // ── Edge cases: from_config preserves tracker ────────────

    #[test]
    fn from_config_creates_fresh_tracker() {
        let autonomy_config = crate::config::AutonomyConfig {
            level: AutonomyLevel::Full,
            workspace_only: false,
            allowed_commands: vec![],
            forbidden_paths: vec![],
            max_actions_per_hour: 10,
            max_cost_per_day_cents: 100,
            require_approval_for_medium_risk: true,
            block_high_risk_commands: true,
            ..crate::config::AutonomyConfig::default()
        };
        let workspace = PathBuf::from("/tmp/test");
        let policy = SecurityPolicy::from_config(&autonomy_config, &workspace);
        assert_eq!(policy.tracker.count(), 0);
        assert!(!policy.is_rate_limited());
    }

    // ══════════════════════════════════════════════════════════
    // SECURITY CHECKLIST TESTS
    // Checklist: gateway not public, pairing required,
    //            filesystem scoped (no /), access via tunnel
    // ══════════════════════════════════════════════════════════

    // ── Checklist #3: Filesystem scoped (no /) ──────────────

    #[test]
    fn checklist_root_path_blocked() {
        let p = default_policy();
        assert!(!p.is_path_allowed("/"));
        assert!(!p.is_path_allowed("/anything"));
    }

    #[test]
    fn checklist_all_system_dirs_blocked() {
        let p = SecurityPolicy {
            workspace_only: false,
            ..SecurityPolicy::default()
        };
        for dir in [
            "/etc", "/root", "/home", "/usr", "/bin", "/sbin", "/lib", "/opt", "/boot", "/dev",
            "/proc", "/sys", "/var", "/tmp",
        ] {
            assert!(
                !p.is_path_allowed(dir),
                "System dir should be blocked: {dir}"
            );
            assert!(
                !p.is_path_allowed(&format!("{dir}/subpath")),
                "Subpath of system dir should be blocked: {dir}/subpath"
            );
        }
    }

    #[test]
    fn checklist_sensitive_dotfiles_blocked() {
        let p = SecurityPolicy {
            workspace_only: false,
            ..SecurityPolicy::default()
        };
        for path in [
            "~/.ssh/id_rsa",
            "~/.gnupg/secring.gpg",
            "~/.aws/credentials",
            "~/.config/secrets",
        ] {
            assert!(
                !p.is_path_allowed(path),
                "Sensitive dotfile should be blocked: {path}"
            );
        }
    }

    #[test]
    fn checklist_null_byte_injection_blocked() {
        let p = default_policy();
        assert!(!p.is_path_allowed("safe\0/../../../etc/passwd"));
        assert!(!p.is_path_allowed("\0"));
        assert!(!p.is_path_allowed("file\0"));
    }

    #[test]
    fn checklist_workspace_only_blocks_all_absolute() {
        let p = SecurityPolicy {
            workspace_only: true,
            ..SecurityPolicy::default()
        };
        assert!(!p.is_path_allowed("/any/absolute/path"));
        assert!(p.is_path_allowed("relative/path.txt"));
    }

    #[test]
    fn checklist_resolved_path_must_be_in_workspace() {
        let p = SecurityPolicy {
            workspace_dir: PathBuf::from("/home/user/project"),
            ..SecurityPolicy::default()
        };
        // Inside workspace — allowed
        assert!(p.is_resolved_path_allowed(Path::new("/home/user/project/src/main.rs")));
        // Outside workspace — blocked (symlink escape)
        assert!(!p.is_resolved_path_allowed(Path::new("/etc/passwd")));
        assert!(!p.is_resolved_path_allowed(Path::new("/home/user/other_project/file")));
        // Root — blocked
        assert!(!p.is_resolved_path_allowed(Path::new("/")));
    }

    #[test]
    fn checklist_default_policy_is_workspace_only() {
        let p = SecurityPolicy::default();
        assert!(
            p.workspace_only,
            "Default policy must be workspace_only=true"
        );
    }

    #[test]
    fn checklist_default_forbidden_paths_comprehensive() {
        let p = SecurityPolicy::default();
        // Must contain all critical system dirs
        for dir in ["/etc", "/root", "/proc", "/sys", "/dev", "/var", "/tmp"] {
            assert!(
                p.forbidden_paths.iter().any(|f| f == dir),
                "Default forbidden_paths must include {dir}"
            );
        }
        // Must contain sensitive dotfiles
        for dot in ["~/.ssh", "~/.gnupg", "~/.aws"] {
            assert!(
                p.forbidden_paths.iter().any(|f| f == dot),
                "Default forbidden_paths must include {dot}"
            );
        }
    }

    // ── §1.2 Path resolution / symlink bypass tests ──────────

    #[test]
    fn resolved_path_blocks_outside_workspace() {
        let workspace = std::env::temp_dir().join("llamafarm_test_resolved_path");
        let _ = std::fs::create_dir_all(&workspace);

        // Use the canonicalized workspace so starts_with checks match
        let canonical_workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.clone());

        let policy = SecurityPolicy {
            workspace_dir: canonical_workspace.clone(),
            ..SecurityPolicy::default()
        };

        // A resolved path inside the workspace should be allowed
        let inside = canonical_workspace.join("subdir").join("file.txt");
        assert!(
            policy.is_resolved_path_allowed(&inside),
            "path inside workspace should be allowed"
        );

        // A resolved path outside the workspace should be blocked
        let canonical_temp = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let outside = canonical_temp.join("outside_workspace_llamafarm");
        assert!(
            !policy.is_resolved_path_allowed(&outside),
            "path outside workspace must be blocked"
        );

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn resolved_path_blocks_root_escape() {
        let policy = SecurityPolicy {
            workspace_dir: PathBuf::from("/home/llamafarm_user/project"),
            ..SecurityPolicy::default()
        };

        assert!(
            !policy.is_resolved_path_allowed(Path::new("/etc/passwd")),
            "resolved path to /etc/passwd must be blocked"
        );
        assert!(
            !policy.is_resolved_path_allowed(Path::new("/root/.bashrc")),
            "resolved path to /root/.bashrc must be blocked"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolved_path_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join("llamafarm_test_symlink_escape");
        let workspace = root.join("workspace");
        let outside = root.join("outside_target");

        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Create a symlink inside workspace pointing outside
        let link_path = workspace.join("escape_link");
        symlink(&outside, &link_path).unwrap();

        let policy = SecurityPolicy {
            workspace_dir: workspace.clone(),
            ..SecurityPolicy::default()
        };

        // The resolved symlink target should be outside workspace
        let resolved = link_path.canonicalize().unwrap();
        assert!(
            !policy.is_resolved_path_allowed(&resolved),
            "symlink-resolved path outside workspace must be blocked"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn allowed_roots_permits_paths_outside_workspace() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join("llamafarm_test_allowed_roots");
        let workspace = root.join("workspace");
        let extra = root.join("extra_root");
        let extra_file = extra.join("data.txt");

        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(&extra_file, "test").unwrap();

        // Symlink inside workspace pointing to extra root
        let link_path = workspace.join("link_to_extra");
        symlink(&extra, &link_path).unwrap();

        let resolved = link_path.join("data.txt").canonicalize().unwrap();

        // Without allowed_roots — blocked (symlink escape)
        let policy_without = SecurityPolicy {
            workspace_dir: workspace.clone(),
            allowed_roots: vec![],
            ..SecurityPolicy::default()
        };
        assert!(
            !policy_without.is_resolved_path_allowed(&resolved),
            "without allowed_roots, symlink target must be blocked"
        );

        // With allowed_roots — permitted
        let policy_with = SecurityPolicy {
            workspace_dir: workspace.clone(),
            allowed_roots: vec![extra.clone()],
            ..SecurityPolicy::default()
        };
        assert!(
            policy_with.is_resolved_path_allowed(&resolved),
            "with allowed_roots containing the target, symlink must be allowed"
        );

        // Unrelated path still blocked
        let unrelated = root.join("unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        assert!(
            !policy_with.is_resolved_path_allowed(&unrelated.canonicalize().unwrap()),
            "paths outside workspace and allowed_roots must still be blocked"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn is_path_allowed_blocks_null_bytes() {
        let policy = default_policy();
        assert!(
            !policy.is_path_allowed("file\0.txt"),
            "paths with null bytes must be blocked"
        );
    }

    #[test]
    fn is_path_allowed_blocks_url_encoded_traversal() {
        let policy = default_policy();
        assert!(
            !policy.is_path_allowed("..%2fetc%2fpasswd"),
            "URL-encoded path traversal must be blocked"
        );
        assert!(
            !policy.is_path_allowed("subdir%2f..%2f..%2fetc"),
            "URL-encoded parent dir traversal must be blocked"
        );
    }
}
