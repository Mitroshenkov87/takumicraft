//! Agent CLIs (Kimi Code, Gemini CLI, OpenCode, Hermes…) run as owned subprocesses with our MCP
//! server, optionally on another machine over ssh. Their JSON event streams become [`AgentEvent`]s.
//!
//! How each CLI is driven lives in [`adapters`] ([`AgentAdapter`], registered in
//! [`AgentAdapters`]). The flags we rely on are checked at run time against `<cli> --help`; when
//! they're missing we fall back to the plain adapter (prompt as an argument, stdout streamed as
//! text) and say so, unless the CLI's plain form is interactive, which keeps its adapter.

pub mod acp;
pub mod adapters;
pub mod grants;
pub mod models;
mod shared;
pub mod unfinished;

pub(crate) use shared::SharedConversation;

pub use acp::AcpConversation;
pub use adapters::{AgentAdapter, AgentAdapters, ArgsCx};

use crate::config::BackendOptions;
use crate::model::Stop;
use crate::{AgentEvent, BackendConfig, Conversation, FailureKind, TurnFailure};
use craft_anything_engine::CancelToken;
use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::process::Process;
use craft_anything_platform::sync::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::Duration;

/// Name our MCP server is registered under.
pub const MCP_NAME: &str = "takumi-anything";

/// Known agent CLIs: (agent id, program, display name).
pub const KNOWN: &[(&str, &str, &str)] = &[
    ("copilot", "copilot", "GitHub Copilot"),
    ("grok", "grok", "Grok Build"),
    ("gemini-cli", "gemini", "Gemini CLI"),
    ("antigravity", "agy", "Antigravity"),
    ("opencode", "opencode", "OpenCode"),
    ("hermes", "hermes", "Hermes Agent"),
    ("qwen-code", "qwen", "Qwen Code"),
    ("goose", "goose", "Goose"),
    ("maki", "maki", "Maki"),
    ("aider", "aider", "Aider"),
    ("dsh", "dsh", "DeepSeek Harness"),
    ("devin", "devin", "Devin"),
    ("kimi-code", "kimi", "Kimi Code CLI"),
    ("zcode", "zcode", "ZCode"),
];

pub fn program_for(agent: &str) -> String {
    KNOWN.iter().find(|(id, _, _)| *id == agent).map(|(_, p, _)| p.to_string()).unwrap_or_else(|| agent.to_string())
}

/// The program a backend runs: the one chosen for it, else the agent's usual name. A chosen path
/// that's gone from this computer is looked for again (#721): an agent that installs each version
/// in a folder of its own moves on every update, so the same file in the newest folder beside the
/// old one is used, else the usual name on PATH. On another computer (ssh) the chosen command is
/// used as it is.
pub fn program_of(config: &BackendConfig, options: &BackendOptions) -> Result<String, ToolError> {
    program_in(config, options, craft_anything_platform::which::search_path())
}

/// The saved program path `program` stands in for, when [`program_of`] chose another one (#721).
/// A bare name found as the same agent elsewhere isn't a replacement, nor is a path that's still
/// there (a saved folder): it isn't gone.
pub fn replaced_program(options: &BackendOptions, program: &str) -> Option<String> {
    let saved = options.command.as_deref().map(str::trim).filter(|c| !c.is_empty() && *c != program)?;
    let path = Path::new(saved);
    (path.parent().is_some_and(|p| !p.as_os_str().is_empty()) && !path.exists()).then(|| saved.to_string())
}

/// Resolve saved commands locally through the shared lookup, but leave SSH commands untouched.
fn program_in(config: &BackendConfig, options: &BackendOptions, search: Option<std::ffi::OsString>) -> Result<String, ToolError> {
    program_in_with_desktop(config, options, search, desktop_candidate)
}

/// [`program_in`] with an injectable off-PATH desktop CLI lookup so tests stay independent of the
/// host machine's installed desktop apps.
fn program_in_with_desktop(
    config: &BackendConfig,
    options: &BackendOptions,
    search: Option<std::ffi::OsString>,
    desktop: impl Fn(&str) -> Option<PathBuf>,
) -> Result<String, ToolError> {
    let usual = program_for(&config.model);
    let local = config.ssh_host.as_deref().is_none_or(|h| h.trim().is_empty());
    let Some(chosen) = options.command.as_deref().map(str::trim).filter(|c| !c.is_empty()) else {
        return if local { Ok(usual_program_with_desktop(&usual, search, desktop(&usual))?.unwrap_or(usual)) } else { Ok(usual) };
    };
    // A folder or app bundle saved before set_command refused it (#467) can't be started: the usual
    // program is used, as when none is chosen.
    if local && Path::new(chosen).is_dir() {
        return Ok(usual_program_with_desktop(&usual, search, desktop(&usual))?.unwrap_or(usual));
    }
    let path = Path::new(chosen);
    let bare = path.parent().is_none_or(|p| p.as_os_str().is_empty());
    if local && bare {
        return Ok(usual_program_with_desktop(chosen, search, desktop(chosen))?.unwrap_or_else(|| chosen.to_string()));
    }
    if !local || path.exists() {
        return Ok(chosen.to_string());
    }
    // Gone, and nothing beside it: the usual program if it's really here, else the saved path, so
    // the error names it.
    Ok(moved_program(path).or_else(|| usual_program_with_desktop(&usual, search, desktop(&usual)).ok().flatten()).unwrap_or_else(|| chosen.to_string()))
}

/// Off-PATH desktop CLI lookup for a bare agent program name (normalizing `opencode.cmd`/`.exe`
/// to `"opencode"`).
fn desktop_candidate(program: &str) -> Option<PathBuf> {
    if is_opencode_name(program) { local_desktop_cli("opencode") } else { local_desktop_cli(program) }
}

/// How to start the usual program: its name, or the real program's path when the name alone would
/// start an older version first on the search path (an OpenCode 1.x binary before an OpenCode 2
/// installation). `None` when nothing has that name.
fn usual_program_with_desktop(usual: &str, search: Option<std::ffi::OsString>, desktop: Option<PathBuf>) -> Result<Option<String>, ToolError> {
    let first = craft_anything_platform::which::which_in(usual, search.clone()).into_iter().next();
    match (first, find_program_with_desktop(usual, search, desktop, OPENCODE_PROBE_BUDGET)) {
        (None, chosen) => Ok(chosen.map(|cli| cli.display().to_string())),
        (Some(first), Some(real)) => Ok(Some(if first == real { usual.to_string() } else { real.display().to_string() })),
        (Some(first), None) => Ok(Some(first.display().to_string())),
    }
}

/// Where an agent's program is on this computer: the first match on the search path that is
/// really it (skipping OpenCode 1.x when OpenCode 2 is available later on the search path or in
/// the desktop app). The desktop app hint and starting a run look through this, and detection
/// through [`find_program_scan`], which picks by the same rule, so what's offered is what runs.
pub fn find_program(program: &str) -> Option<PathBuf> {
    find_program_within(program, OPENCODE_PROBE_BUDGET)
}

/// [`find_program`] with a caller-supplied total budget for multi-candidate OpenCode version
/// probes.
pub(crate) fn find_program_within(program: &str, probe_budget: Duration) -> Option<PathBuf> {
    find_program_with_desktop(program, craft_anything_platform::which::search_path(), desktop_candidate(program), probe_budget)
}

/// [`find_program`] for a scan of several programs: `lookup` lists each folder of its search path
/// once for all of them. `probe_budget` bounds the OpenCode version probes, so that detection can
/// keep them inside its own wait.
pub(crate) fn find_program_scan(program: &str, lookup: &mut craft_anything_platform::which::Lookup, probe_budget: Duration) -> Option<PathBuf> {
    pick_program(program, desktop_candidate(program), probe_budget, |name| craft_anything_platform::which::which_in_scan(name, lookup))
}

/// Off-PATH desktop CLI locations stay here, not in backend tests or command selection.
fn local_desktop_cli(program: &str) -> Option<PathBuf> {
    desktop_cli(program, local_app_data().as_deref())
}

/// Agents whose Windows desktop app keeps the command-line program in its own folder, under
/// another name and off the search path, relative to `%LOCALAPPDATA%` (#1060), with a file it
/// needs beside it to run headless, if any. ZCode's program is the app itself, which runs its
/// `resources\glm\zcode.cjs` as Node (#1781); an app without that script has no headless mode.
const IN_DESKTOP_APP: &[(&str, &str, Option<&str>)] = &[
    ("opencode", r"Programs\ai.opencode.desktop\resources\opencode-cli.exe", None),
    ("zcode", r"Programs\ZCode\ZCode.exe", Some(r"Programs\ZCode\resources\glm\zcode.cjs")),
];

fn local_app_data() -> Option<PathBuf> {
    cfg!(windows).then(|| std::env::var_os("LOCALAPPDATA")).flatten().map(PathBuf::from)
}

/// `program`'s command-line program inside its desktop app, if that's installed under `local_data`.
fn desktop_cli(program: &str, local_data: Option<&Path>) -> Option<PathBuf> {
    let (_, inside, needs) = IN_DESKTOP_APP.iter().find(|(name, _, _)| *name == program)?;
    let local_data = local_data?;
    Some(local_data.join(inside)).filter(|cli| cli.is_file() && needs.is_none_or(|n| local_data.join(n).is_file()))
}

/// Default per-candidate timeout for multi-candidate OpenCode version probes.
/// Unit tests spawn stand-in launchers through the OS shell, which can be slow on a busy machine;
/// test builds get more time so the lookup tests don't fail on the production probe budget.
#[cfg(not(test))]
const OPENCODE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const OPENCODE_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Default total budget across all candidates for multi-candidate OpenCode version probes.
#[cfg(not(test))]
pub(crate) const OPENCODE_PROBE_BUDGET: Duration = Duration::from_secs(4);
#[cfg(test)]
pub(crate) const OPENCODE_PROBE_BUDGET: Duration = Duration::from_secs(60);
/// Upper bound on cached OpenCode candidate probe entries.
const OPENCODE_PROBE_CACHE_CAP: usize = 64;

/// Whether `program` is a bare command name for OpenCode (`opencode`, `opencode.exe`,
/// `opencode.cmd`, `opencode.bat`, `opencode.com`). Explicit paths and unrelated extensions
/// return `false` so callers passing a concrete file path keep exact path lookup semantics.
fn is_opencode_name(program: &str) -> bool {
    let path = Path::new(program);
    let bare = path.parent().is_none_or(|p| p.as_os_str().is_empty());
    let stem_matches = path.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("opencode"));
    let ext_ok = path.extension().is_none_or(|ext| {
        ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("com")
    });
    bare && stem_matches && ext_ok
}

/// Normalized identity key for deduplicating candidate paths and keying the probe cache:
/// resolves symlinks/junctions when possible and folds ASCII case on Windows.
fn candidate_key(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Search `path` for `program` without consulting off-PATH desktop app folders.
#[cfg(test)]
fn find_program_in(program: &str, path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    find_program_with_desktop(program, path, None, OPENCODE_PROBE_BUDGET)
}

/// Collect deduplicated OpenCode candidates across `path` (expanding `PATHEXT` via `"opencode"`
/// even when the caller saved an extensioned bare name like `opencode.cmd`) plus any off-PATH
/// desktop CLI.
fn opencode_candidates(program: &str, matches_of: &mut impl FnMut(&str) -> Vec<PathBuf>, desktop: Option<PathBuf>) -> Vec<PathBuf> {
    let mut matches = matches_of(program);
    if Path::new(program).extension().is_some() {
        matches.extend(matches_of("opencode"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for candidate in matches.into_iter().chain(desktop) {
        if seen.insert(candidate_key(&candidate)) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Search `path` and an optional off-PATH `desktop` CLI for `program`: [`pick_program`] over
/// what `which_in` finds there.
fn find_program_with_desktop(program: &str, path: Option<std::ffi::OsString>, desktop: Option<PathBuf>, probe_budget: Duration) -> Option<PathBuf> {
    pick_program(program, desktop, probe_budget, |name| craft_anything_platform::which::which_in(name, path.clone()))
}

/// Which of the files `matches_of` finds for a name, or the off-PATH `desktop` CLI, is
/// `program`: an OpenCode 2 installation is preferred over OpenCode 1.x (#1111). A single lookup
/// and a scan both pick here, by one rule.
fn pick_program(program: &str, desktop: Option<PathBuf>, probe_budget: Duration, mut matches_of: impl FnMut(&str) -> Vec<PathBuf>) -> Option<PathBuf> {
    let bare = Path::new(program).parent().is_none_or(|p| p.as_os_str().is_empty());
    let desktop = bare.then_some(desktop).flatten();
    if is_opencode_name(program) {
        let candidates = opencode_candidates(program, &mut matches_of, desktop);
        return pick_opencode_candidate(candidates, probe_budget);
    }
    let matches = matches_of(program);
    matches.into_iter().next().or(desktop)
}

/// Cached OpenCode 2 probe result for one normalized path, invalidated when its file metadata
/// changes.
struct OpenCodeProbe {
    mtime: std::time::SystemTime,
    len: u64,
    is_v2: bool,
}

/// Cached probe results for OpenCode candidates, keyed by [`candidate_key`].
/// Only conclusive results (`Some(true)` / `Some(false)`) with a readable modification time are
/// cached so transient failures retry next time and in-place upgrades invalidate the entry.
static OPENCODE_PROBE_CACHE: OnceLock<Mutex<HashMap<PathBuf, OpenCodeProbe>>> = OnceLock::new();

/// Probe whether `candidate` is OpenCode 2 (`run --help` lists `--format` and `--standalone`),
/// reusing the cached result while the file's modification time and size are unchanged (#1111).
fn probe_opencode_v2(candidate: &Path, timeout: Duration) -> Option<bool> {
    let key = candidate_key(candidate);
    let stamp = std::fs::metadata(candidate).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
    let cache = OPENCODE_PROBE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((mtime, len)) = stamp {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guard.get(&key)
            && entry.mtime == mtime
            && entry.len == len
        {
            return Some(entry.is_v2);
        }
    }
    let (help, needed) = adapters::OpenCode.required_flags();
    let result = verify_flags_within(Process::new(candidate), help, needed, timeout);
    if let (Some((mtime, len)), Some(is_v2)) = (stamp, result) {
        let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= OPENCODE_PROBE_CACHE_CAP && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, OpenCodeProbe { mtime, len, is_v2 });
    }
    result
}

/// Choose an OpenCode 2 binary from `candidates` when more than one distinct installation exists,
/// bounded by `total_budget` across the entire loop (#1111).
///
/// With a single candidate, return it directly without spawning a probe: the turn's own
/// `required_flags` check will run it or report the OpenCode 1.x refusal. With multiple candidates,
/// pick the first whose `run --help` lists `--format` and `--standalone` before `total_budget`
/// expires; if none confirm 2.x (or the budget runs out), keep the first candidate in search order
/// so a leading 1.x still triggers the dedicated 1.x refusal and a leading broken launcher still
/// reports its own failure.
fn pick_opencode_candidate(candidates: Vec<PathBuf>, total_budget: Duration) -> Option<PathBuf> {
    pick_opencode_candidate_with(candidates, total_budget, std::time::Instant::now, probe_opencode_v2)
}

fn pick_opencode_candidate_with(
    candidates: Vec<PathBuf>,
    total_budget: Duration,
    mut now: impl FnMut() -> std::time::Instant,
    mut probe: impl FnMut(&Path, Duration) -> Option<bool>,
) -> Option<PathBuf> {
    if candidates.len() <= 1 {
        return candidates.into_iter().next();
    }
    let deadline = now() + total_budget;
    for candidate in &candidates {
        let Some(remaining) = deadline.checked_duration_since(now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        if probe(candidate, remaining.min(OPENCODE_PROBE_TIMEOUT)) == Some(true) {
            return Some(candidate.clone());
        }
    }
    candidates.into_iter().next()
}

/// The same file in the most recently changed sibling of its missing folder, if there is one.
fn moved_program(missing: &Path) -> Option<String> {
    let file = missing.file_name()?;
    let versions = missing.parent()?.parent()?;
    std::fs::read_dir(versions)
        .ok()?
        .flatten()
        .take(256)
        .map(|e| e.path().join(file))
        .filter(|p| p.is_file())
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
        .map(|p| p.display().to_string())
}

pub fn display_for(agent: &str) -> String {
    KNOWN.iter().find(|(id, _, _)| *id == agent).map(|(_, _, d)| d.to_string()).unwrap_or_else(|| agent.to_string())
}

/// The built-in adapter for an agent id (the plain one for agents without their own).
pub fn adapter_for(agent: &str) -> Arc<dyn AgentAdapter> {
    AgentAdapters::built_in().for_agent(agent)
}

/// The MCP server command handed to the CLI.
#[derive(Debug, Clone, PartialEq)]
pub struct McpCommand {
    pub command: String,
    pub args: Vec<String>,
    /// Where the person's notes wait for a builder on this computer (`rebuild::notes`), so an
    /// agent with tool hooks can hand them over at its next step. None for remote runs.
    pub notes: Option<PathBuf>,
}

impl McpCommand {
    /// Our installed CLI (`takumi-anything-cli mcp [--project <dir>] [--inbox <dir>]`). Remote runs
    /// use the name on the remote PATH and have no local project or inbox.
    pub fn local_or_remote(remote: bool, project: Option<PathBuf>, inbox: Option<PathBuf>) -> McpCommand {
        let command = if remote {
            "takumi-anything-cli".to_string()
        } else {
            craft_anything_platform::self_cli_path().map(|p| p.display().to_string()).unwrap_or_else(|| "takumi-anything-cli".to_string())
        };
        let mut args = vec!["mcp".to_string()];
        if let Some(p) = project.filter(|_| !remote) {
            args.push("--project".into());
            args.push(p.display().to_string());
        }
        let notes = inbox.as_deref().filter(|_| !remote).map(crate::rebuild::notes::notes_dir);
        if let Some(i) = inbox.filter(|_| !remote) {
            args.push("--inbox".into());
            args.push(i.display().to_string());
        }
        McpCommand { command, args, notes }
    }
}

/// Whether the `takumi-anything-cli` a builder's tool server runs from (None: there isn't one) can
/// start. Without it an agent stops at its first approval with a stack trace (#91). A check
/// that ran out of time says nothing about the program, so the build goes ahead. Stopping the
/// build ends the check, as `ErrorCode::Cancelled`.
pub fn cli_can_start(cli: Option<&Path>, stop: &CancelToken) -> Result<(), ToolError> {
    const REINSTALL: &str = "Install the latest Takumi Anything again: it keeps this helper next to the app. If you built the app yourself, run `cargo build -p takumi-anything-cli` too.";
    let Some(cli) = cli else {
        return Err(ToolError::new(ErrorCode::EngineMissing, "Takumi Anything's helper program (takumi-anything-cli) is missing, so the builder can't start.")
            .with_remediation(REINSTALL));
    };
    let failed = |why: String| {
        ToolError::new(ErrorCode::EngineMissing, format!("Takumi Anything's helper program at {} wouldn't start: {why}", cli.display()))
            .with_remediation(REINSTALL)
    };
    let stop = stop.clone();
    match Process::new(cli.as_os_str()).arg("--version").timeout(Duration::from_secs(30)).stdout_cap(64 * 1024).cancel_when(move || stop.is_cancelled()).run() {
        Ok(out) if out.success => Ok(()),
        Ok(out) => Err(failed(out.code.map_or_else(|| "it was stopped by the system".to_string(), |c| format!("it exited with code {c}")))),
        Err(e) if e.code == ErrorCode::TimedOut => Ok(()),
        Err(e) if e.code == ErrorCode::Cancelled => Err(e),
        Err(e) => Err(failed(e.message)),
    }
}

/// Whether a local build by `agent` in `cwd` can have our tool server: over ACP every agent is
/// handed it, else its adapter says.
pub fn check_builder_tools(adapter: &dyn AgentAdapter, agent: &str, options: &BackendOptions, cwd: &Path, stop: &CancelToken) -> Result<(), ToolError> {
    if selected_acp_args(adapter, agent, options).is_some() {
        return cli_can_start(craft_anything_platform::self_cli_path().as_deref(), stop);
    }
    adapter.check_native_options(options, Some(cwd))?;
    adapter.check_tool_server(stop)
}

/// The requested transport, shared by builder preflight and execution. ACP cannot carry explicit
/// catalogue model/variant selections yet, so those must pass the native adapter's checks.
fn selected_acp_args(adapter: &dyn AgentAdapter, agent: &str, options: &BackendOptions) -> Option<&'static [&'static str]> {
    if adapter.has_model_catalog() && !adapter.requires_acp() && (options.cli_model.is_some() || options.cli_thinking.is_some()) {
        return None;
    }
    acp::acp_args(agent).filter(|_| options.acp.unwrap_or_else(|| adapter.requires_acp()))
}

/// The permission-prompt tool a builder run routes its approvals through.
pub const APPROVAL_TOOL: &str = craft_anything_engine::tools::interaction_tools::APPROVE_TOOL;

/// The fix for a builder that can't work in a Clean room: the view offers it as one button that
/// turns Deep mode on and builds again, instead of a Try again that is refused the same way.
/// Shown translated.
pub const DEEP_BUILD_FIX: &str = "Turn on Deep mode and build again, or choose another AI in Settings → AI.";

/// Kimi Code's refusal of a Clean room build. Shown translated.
pub const KIMI_NO_CLEAN_ROOM: &str =
    "Kimi Code can't build in a Clean room: it reads, and may edit, files without asking, so nothing keeps it away from the original.";

/// Grok Build's refusal of a Clean room build. Shown translated.
pub const GROK_NO_CLEAN_ROOM: &str =
    "Grok Build can't build in a Clean room: it reads and edits files without asking, so nothing keeps it away from the original.";

/// Whether a backend can build in a Clean room. An API backend can (our own loop gives it only the
/// Clean room tools); a coding agent can unless its adapter refuses a Clean room build, as Kimi
/// Code, Grok Build and Aider do, since their own reads can't be checked. The picker labels each
/// AI by this, and Clean room can't be chosen while one that can't is.
pub fn holds_clean_room(config: &crate::BackendConfig) -> bool {
    config.kind != crate::BackendKind::AgentCli || adapter_for(&config.model).validate_access(Access::CleanRoomBuild).is_ok()
}

/// Whether a failure's fix is [`DEEP_BUILD_FIX`].
pub fn needs_deep_build(remediation: Option<&str>) -> bool {
    remediation == Some(DEEP_BUILD_FIX)
}

/// What an agent run may do with files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Only analyse: no edits.
    Analyse,
    /// The same in Clean room (#564): the agent's own file, shell and web tools are refused outright,
    /// so it works only through our tool server, which keeps the original out of reach. It isn't
    /// left to the agent's defaults (they allow reads in its folder and may change).
    CleanRoomAnalyse,
    /// Build: read freely, edit through our approval tool (which asks the person when needed).
    Build,
    /// Build in Clean room: every read and edit goes through our approval tool, which keeps the
    /// original out of reach.
    CleanRoomBuild,
    /// A question about a build: read the project's files, change nothing, keep no session.
    Question,
    /// The same in Clean room: no file tools at all (the answer comes from what it knows and
    /// what the question says), so the original stays out of reach.
    CleanRoomQuestion,
}

/// argv (after the program) for one prompt.
pub fn build_args(
    adapter: &dyn AgentAdapter,
    opts: &BackendOptions,
    prompt: &str,
    preamble: &str,
    mcp: &McpCommand,
    resume: Option<&str>,
    access: Access,
) -> Vec<String> {
    args_for(adapter, opts, prompt, preamble, mcp, resume, access, None, None)
}

/// [`build_args`], with the message already written to `message_file` for an adapter that
/// [reads it there](AgentAdapter::reads_message_file).
#[expect(clippy::too_many_arguments, reason = "build_args' inputs, the message file and the run's folder")]
fn args_for(
    adapter: &dyn AgentAdapter,
    opts: &BackendOptions,
    prompt: &str,
    preamble: &str,
    mcp: &McpCommand,
    resume: Option<&str>,
    access: Access,
    message_file: Option<&Path>,
    run_dir: Option<&Path>,
) -> Vec<String> {
    // A leading dash would be read as a flag.
    let prompt = if prompt.starts_with('-') { format!(" {prompt}") } else { prompt.to_string() };
    let builder = matches!(access, Access::Build | Access::CleanRoomBuild);
    let question = matches!(access, Access::Question | Access::CleanRoomQuestion);
    let reads_checked = matches!(access, Access::CleanRoomBuild | Access::CleanRoomQuestion | Access::CleanRoomAnalyse);
    adapter.args(&ArgsCx { options: opts, prompt: &prompt, preamble, mcp, resume, builder, reads_checked, question, message_file, run_dir })
}

/// A builder on an API key is capped at what is left of the project's spending limit (`cap`, in
/// cents), by an agent that takes a cap (R5.3). The cap goes first, where the saved extra arguments go.
fn with_spending_cap(adapter: &dyn AgentAdapter, cap: Option<&std::sync::atomic::AtomicU64>, builder: bool, args: &mut Vec<String>) {
    let cap = cap.map(|c| c.load(Ordering::SeqCst)).filter(|c| builder && *c != NO_SPENDING_CAP);
    if let Some(extra) = cap.and_then(|cents| adapter.budget_args(cents as f64 / 100.0)) {
        args.splice(0..0, extra);
    }
}

/// The message written to a private file for one run, removed when the run is over.
struct MessageFile(PathBuf);

impl MessageFile {
    /// None when it couldn't be written: the message then goes in argv as before.
    fn write(dir: &Path, text: &str) -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = dir.join(format!("craft-anything-message-{}-{nanos}-{n}.txt", std::process::id()));
        match craft_anything_platform::fs::write_atomic_private(&path, text.as_bytes()) {
            Ok(()) => Some(Self(path)),
            Err(e) => {
                log::warn!("couldn't write the message to a file, so it goes on the command line: {}", e.message);
                None
            }
        }
    }
}

impl Drop for MessageFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A folder of one run's own for the files it writes — a tool server's config, an overlay carrying
/// the chosen model — deleted when the run is over, a stopped run included. A tool server's config
/// may hold a key inline, and copies of a key must not pile up in the temporary folder; private is
/// not the same as gone.
struct RunDir(PathBuf);

impl RunDir {
    /// None when the folder can't be made: the run then writes no files, as some adapters already
    /// do without one, rather than writing them somewhere they would stay.
    fn make() -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("craft-anything-run-{}-{n}", std::process::id()));
        // `create_dir` refuses a path that is already there, so a folder prepared beforehand is
        // never written through.
        match private_dir().create(&dir) {
            Ok(()) => Some(Self(dir)),
            Err(e) => {
                log::warn!("couldn't make a folder for this run's files, so it writes none: {}", dir.display());
                let _ = e;
                None
            }
        }
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        // The whole folder: an adapter writes one or two files inside it, and nothing else may.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A builder for one run's folder, owner-only from the moment it exists.
#[cfg(unix)]
fn private_dir() -> std::fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt as _;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    builder
}

#[cfg(not(unix))]
fn private_dir() -> std::fs::DirBuilder {
    std::fs::DirBuilder::new()
}

/// What a run may do with files: a question reads only, a builder builds, anything else analyses;
/// Deep mode or not decides whether the original is in reach (#564).
fn access_for(builder: bool, deep: bool, question: bool) -> Access {
    match (builder, deep, question) {
        (_, true, true) => Access::Question,
        (_, false, true) => Access::CleanRoomQuestion,
        (true, true, false) => Access::Build,
        (true, false, false) => Access::CleanRoomBuild,
        (false, true, false) => Access::Analyse,
        (false, false, false) => Access::CleanRoomAnalyse,
    }
}

/// Whether the help of the program `proc` starts (as the adapter starts it, so a desktop app runs
/// headless here too) mentions every required flag (10 s limit, stdin closed); `None` when the
/// help couldn't be read (the program is missing, or too slow).
pub fn verify_flags(proc: Process, help_args: &[&str], needed: &[&str]) -> Option<bool> {
    verify_flags_within(proc, help_args, needed, Duration::from_secs(10))
}

/// [`verify_flags`] with a caller-chosen timeout.
fn verify_flags_within(proc: Process, help_args: &[&str], needed: &[&str], timeout: Duration) -> Option<bool> {
    if needed.is_empty() {
        return Some(true);
    }
    match proc.args(help_args).timeout(timeout).stdout_cap(256 * 1024).run() {
        Ok(out) => {
            let text = format!("{}{}", out.stdout_text(), out.stderr_text());
            if needed.iter().all(|f| text.contains(f)) {
                return Some(true);
            }
            // A failed probe that printed no usage (a broken launcher) says nothing about the version.
            (out.code == Some(0) || text.to_ascii_lowercase().contains("usage")).then_some(false)
        }
        Err(_) => None,
    }
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Parses one CLI's output stream: the adapter reads each line, this keeps what it learned.
pub struct StreamParser {
    adapter: Arc<dyn AgentAdapter>,
    pub session_id: Option<String>,
    /// The agent's own session for this run, kept even when it can't be resumed
    /// ([`AgentAdapter::resumes`]), so a turn that doesn't finish can be cleaned up
    /// ([`AgentAdapter::discard_unfinished`]).
    pub run_session: Option<String>,
    pub tool_names: HashMap<String, String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    /// A missing or invalid per-step cost cannot become a complete turn total later.
    cost_incomplete: bool,
    pub saw_result: bool,
    /// The run was asked to continue a saved session the agent can't continue: it doesn't have it
    /// (it lives on another computer, or under another folder), or the session has grown too long
    /// to take another message. Either way it did nothing, and the next message starts a new one.
    pub session_missing: bool,
    /// A protocol fact about the failed turn, independent of the text shown to the person.
    pub failure: Option<TurnFailure>,
    /// This run's stream carried a token count (`input_tokens`/`output_tokens` were read from it,
    /// zero or not). An agent that never reports one leaves it false, so its zeros mean "unknown".
    pub usage_reported: bool,
    /// The stream showed the agent doing something: text, a tool call or a consent request.
    pub did_work: bool,
    /// The stream (stdout or stderr) said something went wrong.
    pub said_error: bool,
    /// The stream line that ended the turn ([`Self::saw_result`]), as printed: an empty turn's log
    /// keeps it, and not the rest of the stream, which may echo the person's message (#2431).
    pub result_line: Option<String>,
}

/// The id of one of our own tools as a builder names it in a permission request
/// (`mcp__takumi-anything__core_session_show`, `takumi-anything__core_session_show`); None for anything else.
pub fn own_tool_id(name: &str) -> Option<&str> {
    name.strip_prefix(&format!("mcp__{MCP_NAME}__")).or_else(|| name.strip_prefix(&format!("{MCP_NAME}__")))
}

fn short_tool(name: &str) -> String {
    name.strip_prefix(&format!("mcp__{MCP_NAME}__")).or_else(|| name.strip_prefix(&format!("{MCP_NAME}__"))).unwrap_or(name).to_string()
}

fn find_evidence_id(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(pos) = rest.find("ev_") {
        let cand = rest.get(pos..pos + 67).unwrap_or_default();
        if craft_anything_evidence::is_evidence_id(cand) {
            return Some(cand.to_string());
        }
        rest = rest.get(pos + 3..).unwrap_or_default();
    }
    None
}

fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn summary_of(s: &str) -> String {
    s.chars().take(200).collect()
}

impl StreamParser {
    /// A parser for one run, reading lines the way `adapter` says.
    pub fn new(adapter: Arc<dyn AgentAdapter>) -> Self {
        StreamParser {
            adapter,
            session_id: None,
            run_session: None,
            tool_names: HashMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            cost_usd: None,
            cost_incomplete: false,
            saw_result: false,
            session_missing: false,
            failure: None,
            usage_reported: false,
            did_work: false,
            said_error: false,
            result_line: None,
        }
    }

    /// Keep what `events`, parsed from this run's output, say about the turn (see
    /// [`StreamParser::did_work`] and [`StreamParser::said_error`]).
    pub fn note(&mut self, events: &[AgentEvent]) {
        for e in events {
            match e {
                AgentEvent::TextDelta { text } => self.did_work |= !text.trim().is_empty(),
                AgentEvent::PlanUpdated { steps } => self.did_work |= !steps.is_empty(),
                AgentEvent::ToolStarted { .. } | AgentEvent::ToolFinished { .. } | AgentEvent::ConsentNeeded { .. } => self.did_work = true,
                AgentEvent::Error { .. } => self.said_error = true,
                _ => {}
            }
        }
    }

    /// Events for one output line.
    pub fn line(&mut self, line: &str) -> Vec<AgentEvent> {
        if !self.adapter.streams_json() {
            let events = vec![AgentEvent::TextDelta { text: format!("{line}\n") }];
            self.note(&events);
            return events;
        }
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            // Non-JSON lines (warnings, banners) are shown as status, not answer text.
            let t = line.trim();
            return if t.is_empty() { Vec::new() } else { vec![AgentEvent::Status { text: summary_of(t) }] };
        };
        let adapter = self.adapter.clone();
        let events = adapter.parse(self, &v);
        self.note(&events);
        events
    }

    /// A tool call began (adapters call this from `parse`).
    pub fn started(&mut self, id: &str, name: &str, input: Value) -> AgentEvent {
        let tool = short_tool(name);
        self.tool_names.insert(id.to_string(), tool.clone());
        AgentEvent::ToolStarted { call_id: id.to_string(), tool, input }
    }

    /// A tool call ended.
    pub fn finished(&mut self, id: &str, ok: bool, text: &str) -> AgentEvent {
        let tool = self.tool_names.get(id).cloned().unwrap_or_default();
        AgentEvent::ToolFinished { call_id: id.to_string(), tool, ok, summary: summary_of(text), evidence_id: find_evidence_id(text) }
    }
}

/// Everything needed to run one CLI backend.
#[derive(Debug, Clone)]
pub struct CliSpec {
    pub config: BackendConfig,
    pub options: BackendOptions,
    pub beginner: bool,
    /// The working folder (and, without `builder`, the investigation handed to our MCP server).
    pub project: Option<PathBuf>,
    /// The desktop's open targets, active last; the MCP child restores them before serving.
    pub targets: Vec<craft_anything_engine::target::TargetContext>,
    /// Build mode: the agent may edit files in the working folder.
    pub builder: Option<Builder>,
    /// A saved agent session to continue.
    pub resume: Option<String>,
    /// Deep mode: our MCP server runs in it, and a builder sees every tool and may read files
    /// anywhere. In Clean room a builder sees only Clean room's tools, and every file it reads
    /// goes through the approval policy.
    pub deep: bool,
    /// Replaces the default analysis preamble.
    pub preamble: Option<String>,
    /// How each agent CLI is driven.
    pub adapters: AgentAdapters,
    /// A question about a build: read-only, with a fresh session or an unkept fork, so the
    /// builder's own session is never changed. Only adapters that
    /// [answer questions](adapters::AgentAdapter::answers_questions) take it.
    pub question: bool,
    /// Where a failed run writes what's known about it ([`crate::failure_log`]). None writes no log.
    pub logs: Option<PathBuf>,
    /// The backend's stored API key, for an ACP agent that asks the host to authenticate before a
    /// session opens (Devin). None for agents that sign in some other way.
    pub key: Option<String>,
    /// A builder's ceiling for one of its own shell commands (`build.command_limit_minutes`).
    /// Unused without `builder`.
    pub command_limit: std::time::Duration,
    /// What a builder on an API key may spend in its next turn, in cents, set by the build before
    /// each turn: an agent that takes a cap of its own is given it
    /// (R5.3). [`NO_SPENDING_CAP`], or `None`, gives none.
    pub spending_cap: Option<Arc<std::sync::atomic::AtomicU64>>,
}

/// [`CliSpec::spending_cap`]'s value when the project has no spending limit.
pub const NO_SPENDING_CAP: u64 = u64::MAX;

/// What a building run needs besides the working folder.
#[derive(Debug, Clone)]
pub struct Builder {
    /// The investigation project our MCP server keeps evidence in.
    pub investigation: Option<PathBuf>,
    /// Where questions and approvals for the person go.
    pub inbox: PathBuf,
}

/// Our MCP server for `spec`, in the run's mode whatever the saved settings say; a builder's lists
/// every tool in Deep mode.
fn mcp_for(spec: &CliSpec, remote: bool) -> McpCommand {
    let mut mcp = match &spec.builder {
        Some(b) => McpCommand::local_or_remote(remote, b.investigation.clone(), Some(b.inbox.clone())),
        None => McpCommand::local_or_remote(remote, spec.project.clone(), None),
    };
    mcp.args.push(if spec.deep { "--deep" } else { "--clean-room" }.into());
    if spec.deep && spec.builder.is_some() {
        mcp.args.push("--all-tools".into());
    }
    if !remote {
        for target in spec.targets.iter().skip(spec.targets.len().saturating_sub(128)) {
            if let Ok(target) = serde_json::to_string(target) {
                mcp.args.extend(["--target".into(), target]);
            }
        }
    }
    mcp
}

impl CliSpec {
    pub fn new(config: BackendConfig, options: BackendOptions, beginner: bool, project: Option<PathBuf>) -> Self {
        CliSpec {
            config,
            options,
            beginner,
            project,
            targets: Vec::new(),
            builder: None,
            resume: None,
            deep: false,
            preamble: None,
            logs: None,
            adapters: AgentAdapters::built_in(),
            question: false,
            key: None,
            command_limit: craft_anything_engine::settings::BuildSettings::default().command_limit(),
            spending_cap: None,
        }
    }
}

/// The conversation for a chat with an agent CLI: over ACP when the backend enables or requires
/// it and the agent speaks it (a local, non-building run), else one CLI run per message.
pub fn conversation(spec: CliSpec) -> Box<dyn Conversation> {
    match acp_for(&spec).filter(|_| spec.builder.is_none()) {
        // In Clean room the agent's own file, shell and web requests are refused, not put to the
        // person as a card they could allow with one click (#564).
        Some(c) if !spec.deep => Box::new(c.with_approver(acp::clean_room_chat_approver())),
        Some(c) => Box::new(c),
        None => Box::new(CliConversation::new(spec)),
    }
}

/// The conversation for a builder run: over ACP (permission requests decided by `approver`, the
/// approval policy) when the backend enables or requires it and the agent speaks it, else one
/// CLI run per message (approvals through our approval tool).
pub fn builder_conversation(spec: CliSpec, approver: acp::Approver) -> Box<dyn Conversation> {
    match acp_for(&spec) {
        Some(c) => Box::new(c.with_approver(approver)),
        None => Box::new(CliConversation::new(spec)),
    }
}

/// An ACP conversation for a local backend that enables or requires ACP. The adapter chooses
/// the tool restrictions for this access mode; questions omit MCP startup flags and never load
/// the builder's session. Unsupported routes return to the CLI runner, which refuses ACP-only agents.
fn acp_for(spec: &CliSpec) -> Option<AcpConversation> {
    let agent = spec.config.model.clone();
    let adapter = spec.adapters.for_agent(&agent);
    if spec.question && !adapter.answers_questions() {
        return None;
    }
    let local = spec.config.ssh_host.as_deref().is_none_or(|h| h.trim().is_empty());
    let acp_args = selected_acp_args(adapter.as_ref(), &agent, &spec.options).filter(|_| local)?;
    // No program to start: the plain run reports why.
    let program = program_of(&spec.config, &spec.options).ok()?;
    // Same modes as the plain runner, including Clean room chat (no builder, not deep).
    let access = access_for(spec.builder.is_some(), spec.deep, spec.question);
    let mut args = adapter.acp_options(&spec.options, access);
    args.extend(acp_args.iter().map(|a| a.to_string()));
    args.extend(acp::model_args(&agent, spec.options.cli_model.as_deref()));
    // After the mode words and model flag, still before a trailing subcommand (`stdio` for Grok).
    args.extend(adapter.acp_mode_options(&spec.options, access));
    let cwd = spec.project.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_else(std::env::temp_dir);
    let mcp = mcp_for(spec, false);
    if !spec.question {
        args.extend(adapter.acp_mcp_options(&mcp));
    }
    args.extend(adapter.acp_trailing().iter().map(|word| (*word).to_string()));
    let preamble = spec.preamble.clone().unwrap_or_else(|| crate::prompt::cli_preamble(spec.beginner));
    let session_config = adapter.acp_session_config(&spec.options);
    let auth = acp::key_auth_method(&agent).map(str::to_string).zip(spec.key.clone());
    Some(
        AcpConversation::new(&spec.config.name, &agent, program, args, cwd, mcp, if spec.question { None } else { spec.resume.clone() })
            .with_validation(adapter.validate_options(&spec.options))
            .with_access_limit(adapter.validate_access(access))
            .with_adapter(adapter)
            .with_question(spec.question)
            .with_session_config(session_config)
            .with_preamble(preamble)
            .with_logs(spec.logs.clone())
            .with_auth(auth)
            .with_deep(spec.deep),
    )
}

/// Copilot's selectable models from a fresh local ACP session, without `auto`. No MCP server or
/// model prompt is sent, and a stale model override can't prevent the
/// catalogue from loading. Blocking, with a 15-second metadata wait: call off the UI thread.
pub fn acp_model_choices(config: &BackendConfig, options: &BackendOptions) -> Result<Vec<String>, ToolError> {
    let mut spec = CliSpec::new(config.clone(), options.clone(), false, None);
    spec.question = true;
    spec.options.cli_model = None;
    spec.options.cli_context = None;
    spec.options.cli_reasoning_effort = None;
    spec.options.effort = None;
    let conversation = acp_for(&spec).ok_or_else(|| ToolError::invalid("This agent needs a local ACP connection to list its models."))?;
    let mut models = conversation.model_choices(Duration::from_secs(15))?;
    models.retain(|model| model != "auto");
    Ok(models)
}

/// Discover settings for the backend's selected model, without a tool server or model prompt.
pub fn acp_model_tuning(config: &BackendConfig, options: &BackendOptions, stop: &Stop) -> Result<crate::model_options::ModelTuning, ToolError> {
    stop.check()?;
    let metadata = acp_model_metadata(config, options, None, stop)?;
    Ok(crate::model_options::ModelTuning::from_metadata(metadata.current_model, &metadata.config_options))
}

pub(crate) fn acp_model_metadata(
    config: &BackendConfig,
    options: &BackendOptions,
    directory: Option<&Path>,
    stop: &Stop,
) -> Result<acp::ModelMetadata, ToolError> {
    let mut spec = CliSpec::new(config.clone(), options.clone(), false, directory.map(Path::to_path_buf));
    spec.question = true;
    spec.options.cli_context = None;
    spec.options.cli_reasoning_effort = None;
    spec.options.cli_thinking = None;
    spec.options.effort = None;
    let conversation = acp_for(&spec).ok_or_else(|| ToolError::invalid("Model settings need a local ACP connection."))?;
    conversation.model_metadata_with_stop(Duration::from_secs(15), stop)
}

/// A conversation backed by an agent CLI. Each message is one CLI run; agents that resume continue
/// the previous session.
pub struct CliConversation {
    spec: CliSpec,
    tx: Sender<AgentEvent>,
    rx: Receiver<AgentEvent>,
    busy: Arc<AtomicBool>,
    stop: Stop,
    session: Arc<Mutex<Option<String>>>,
    verified: Arc<Mutex<Option<bool>>>,
    /// The last run's saved session wasn't there (see [`Conversation::session_lost`]).
    lost: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<TurnFailure>>>,
    /// The last run did nothing (see [`Conversation::last_turn_empty`]).
    empty: Arc<AtomicBool>,
}

impl CliConversation {
    /// A conversation run as `spec` says; with `spec.resume`, its first message continues that
    /// saved session.
    pub fn new(spec: CliSpec) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let session = Arc::new(Mutex::new(spec.resume.clone()));
        CliConversation {
            spec,
            tx,
            rx,
            busy: Arc::default(),
            stop: Stop::default(),
            session,
            verified: Arc::default(),
            lost: Arc::default(),
            failure: Arc::default(),
            empty: Arc::default(),
        }
    }

    /// The agent's session id once a run has reported it (to continue later).
    pub fn session_id(&self) -> Option<String> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn send_prompt(&mut self, text: &str, retry: bool) {
        if self.busy.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(AgentEvent::Error {
                message: "Still working on the last message.".into(),
                remediation: Some("Wait for it to finish or press stop.".into()),
                log: None,
            });
            return;
        }
        self.stop.reset();
        self.lost.store(false, Ordering::SeqCst);
        self.empty.store(false, Ordering::SeqCst);
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let (spec, tx, stop, busy) = (self.spec.clone(), self.tx.clone(), self.stop.clone(), self.busy.clone());
        let state = RunState {
            session: self.session.clone(),
            verified: self.verified.clone(),
            lost: self.lost.clone(),
            failure: self.failure.clone(),
            empty: self.empty.clone(),
        };
        let text = text.to_string();
        let spawned = std::thread::Builder::new().name("ai-cli".into()).spawn(move || {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_cli(&spec, &text, retry, &tx, &stop, &state))).unwrap_or_else(|_| {
                let _ = tx.send(AgentEvent::Error { message: "The agent runner hit a bug and stopped safely.".into(), remediation: None, log: None });
                nothing_done(&spec.config.name)
            });
            end_turn(&busy, done, |e| {
                let _ = tx.send(e);
            });
        });
        if spawned.is_err() {
            let _ = self.tx.send(AgentEvent::Error { message: "Couldn't start a worker thread.".into(), remediation: None, log: None });
            end_turn(&self.busy, nothing_done(&self.spec.config.name), |e| {
                let _ = self.tx.send(e);
            });
        }
    }
}

/// The environment an agent program runs with. Our own CLI, started from inside the agent, gets
/// the run's mode, so it stays in Clean room unless the run is `deep`. `command_limit` is a
/// builder's ceiling for one shell command; `None` is not a builder.
fn agent_env(command_limit: Option<std::time::Duration>, deep: bool) -> Vec<(&'static str, String)> {
    let tool = match command_limit {
        Some(_) => 24 * 3600,
        None => 40 * 60,
    };
    let ms = |secs: u64| (secs * 1000).to_string();
    vec![
        ("MCP_TOOL_TIMEOUT", ms(tool)),
        // Our own CLI, started from inside the agent, calls tools as an agent (not the person),
        // in the run's mode.
        (craft_anything_engine::AGENT_ENV, craft_anything_engine::agent_env_value(deep).into()),
    ]
}

/// The command run on another computer over SSH. ssh passes on none of our environment, so it is
/// set there with `env`. The result is the line for the remote shell, every word quoted, except
/// that a value starting with `~/` gets that computer's home folder (a quoted `~` is just a name).
fn remote_command(program: &str, args: Vec<String>, env: &[(&'static str, String)]) -> String {
    use crate::ssh::shell_quote;
    let set = env.iter().map(|(k, v)| match v.strip_prefix("~/") {
        Some(rest) => format!("{k}=\"$HOME\"/{}", shell_quote(rest)),
        None if v == "~" => format!("{k}=\"$HOME\""),
        None => shell_quote(&format!("{k}={v}")),
    });
    let words = std::iter::once(program.to_string()).chain(args).map(|a| shell_quote(&a));
    std::iter::once("env".to_string()).chain(set).chain(words).collect::<Vec<_>>().join(" ")
}

/// The run's shared state: the session it continues and reports, whether the agent's flags were
/// checked, whether the session it was to continue was missing, and whether the run did nothing.
struct RunState {
    session: Arc<Mutex<Option<String>>>,
    verified: Arc<Mutex<Option<bool>>>,
    lost: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<TurnFailure>>>,
    empty: Arc<AtomicBool>,
}

/// End a turn: take the next message first, then say the turn is done (`send(done)`), since
/// whoever reads `TurnDone` may send the next message at once. The other order refuses it ("Still
/// working") with no `TurnDone`, and the caller waits forever.
fn end_turn(busy: &AtomicBool, done: AgentEvent, send: impl FnOnce(AgentEvent)) {
    busy.store(false, Ordering::SeqCst);
    send(done);
}

/// The `TurnDone` that ends a turn of `backend` with no usage to report.
fn nothing_done(backend: &str) -> AgentEvent {
    AgentEvent::TurnDone { backend: backend.to_string(), input_tokens: 0, output_tokens: 0, tokens_unknown: false, cost_usd: None, cost_is_estimate: false }
}

/// How long a turn's process may keep running after its stream already said the turn was done
/// (its final `result` line, or another adapter's equivalent) before we stop waiting on
/// it. The turn is over once the stream says so; a shutdown hook or cleanup step that hangs after
/// that must not leave the build "Pausing" for as long as the idle timeout allows (hours, for a
/// builder turn, since a hung hook alone never touches stdout again to reset it).
const RESULT_GRACE: Duration = Duration::from_secs(5);

/// One message as one run of the agent's program (here or over SSH), its events sent on `tx`
/// as they come. Returns the `TurnDone` that ends the turn, whatever happened, for the caller to
/// send once the conversation can take the next message. The session it reports is kept for the
/// next message; one it was asked to continue but doesn't have is forgotten and flagged in
/// `state.lost` before the error that says so is sent.
fn run_cli(spec: &CliSpec, text: &str, retry: bool, tx: &Sender<AgentEvent>, stop: &Stop, state: &RunState) -> AgentEvent {
    let RunState { session, verified, lost, failure, empty } = state;
    let name = spec.config.name.clone();
    let agent = spec.config.model.clone();
    let program = match program_of(&spec.config, &spec.options) {
        Ok(program) => program,
        Err(e) => {
            let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
            return nothing_done(&name);
        }
    };
    let remote = spec.config.ssh_host.clone().filter(|h| !h.trim().is_empty());
    // A folder chosen for it is on the computer it runs on: on another one, it's set below.
    let mut adapter = match remote {
        None => spec.adapters.for_backend(&agent, &spec.options),
        Some(_) => spec.adapters.for_agent(&agent),
    };
    if adapter.requires_acp() {
        let sign_in = adapter.sign_in_fix().map(|fix| format!(" {fix}")).unwrap_or_default();
        let _ = tx.send(AgentEvent::Error {
            message: format!("{name} requires a local ACP connection."),
            remediation: Some(format!("Run {} on this computer, remove the SSH host and do not disable ACP.{sign_in}", display_for(&agent))),
            log: None,
        });
        return nothing_done(&name);
    }
    // An access mode this agent can't hold (Clean room, for one whose reads we can't check) is
    // refused before anything else starts.
    if let Err(e) = adapter.validate_access(access_for(spec.builder.is_some(), spec.deep, spec.question)) {
        let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
        return nothing_done(&name);
    }
    // The folder the agent's process starts in below.
    let cwd = remote.is_none().then(|| spec.project.clone().or_else(|| std::env::current_dir().ok())).flatten();
    let checked = match remote.as_deref() {
        Some(host) => adapter.check_remote_options(&spec.options, host, stop),
        None => adapter.check_native_options(&spec.options, cwd.as_deref()),
    };
    if let Err(e) = checked {
        let event = if e.code == ErrorCode::Cancelled {
            AgentEvent::Status { text: "Stopped.".into() }
        } else {
            AgentEvent::Error { message: e.message, remediation: e.remediation, log: None }
        };
        let _ = tx.send(event);
        return nothing_done(&name);
    }
    if let Err(e) = adapter.validate_model(&spec.config, &spec.options, spec.project.as_deref(), stop) {
        let event = if e.code == ErrorCode::Cancelled {
            AgentEvent::Status { text: "Stopped.".into() }
        } else {
            AgentEvent::Error { message: e.message, remediation: e.remediation, log: None }
        };
        let _ = tx.send(event);
        return nothing_done(&name);
    }
    let (help, needed) = adapter.required_flags();
    if !needed.is_empty() {
        let checked = match remote {
            Some(_) => Some(true), // can't cheaply check a remote CLI; its errors are streamed back
            None => {
                // Only a help with the flags is kept: anything else is checked again next turn, so
                // a program updated in place is seen.
                let mut v = verified.lock().unwrap_or_else(PoisonError::into_inner);
                if *v != Some(true) {
                    *v = verify_flags(adapter.process(&program), help, needed);
                }
                *v
            }
        };
        let ok = checked == Some(true);
        if !ok && adapter.plain_fallback() {
            let _ = tx.send(AgentEvent::Status {
                text: format!("{program}'s help doesn't list {} here, so it runs with the plain adapter (prompt in, text out).", needed.join(" / ")),
            });
            adapter = Arc::new(adapters::Plain);
            // A saved session cannot be continued through the adapter that will actually run.
            // Forget it before retry chooses between the original request and a continuation.
            *session.lock().unwrap_or_else(PoisonError::into_inner) = None;
        } else if !ok {
            // Only a help that was read and lacks the flags says which version this is (#1111).
            if let Some((message, remediation)) = adapter.missing_flags_error().filter(|_| checked == Some(false)) {
                let _ = tx.send(AgentEvent::Error { message: message.into(), remediation: Some(remediation.into()), log: None });
                return nothing_done(&name);
            }
            let _ = tx.send(AgentEvent::Status { text: format!("Couldn't confirm that {program} has {}; trying it anyway.", needed.join(" / ")) });
        }
    }
    let preamble = spec.preamble.clone().unwrap_or_else(|| crate::prompt::cli_preamble(spec.beginner));
    let mut mcp = mcp_for(spec, remote.is_some());
    if let Some(path) = remote.as_deref().and_then(adapters::remote_cli_path) {
        mcp.command = path;
    }
    let resume = session.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let text = if retry && adapter.resumes() && resume.is_some() { crate::failure::CONTINUE_TURN } else { text };
    let builder = spec.builder.is_some();
    // A question goes only to an agent that can be held to reading (a fallback adapter can't).
    if spec.question && !adapter.answers_questions() {
        let _ = tx.send(AgentEvent::Error {
            message: format!("{name} can't be kept to only reading here, so it isn't asked questions about a build."),
            remediation: Some("Ask with Kimi Code, Grok or Copilot, or with an AI that has an API key.".into()),
            log: None,
        });
        return nothing_done(&name);
    }
    let access = access_for(spec.builder.is_some(), spec.deep, spec.question);
    // Kept until the run is over; over SSH the file would be on the wrong computer.
    let message_file =
        (remote.is_none() && adapter.reads_message_file()).then(|| MessageFile::write(&std::env::temp_dir(), &format!("{preamble}{text}"))).flatten();
    // Files this run writes are kept here and removed with it, over SSH too: an adapter that writes
    // them writes them where the agent runs, and the folder's name is what the run is given.
    let run_dir = adapter.run_files().then(RunDir::make).flatten();
    let resume_arg = if adapter.resumes() { resume.as_deref() } else { None };
    let mut args = args_for(
        adapter.as_ref(),
        &spec.options,
        text,
        &preamble,
        &mcp,
        resume_arg,
        access,
        message_file.as_ref().map(|f| f.0.as_path()),
        run_dir.as_ref().map(|d| d.0.as_path()),
    );
    with_spending_cap(adapter.as_ref(), spec.spending_cap.as_deref(), builder, &mut args);
    // A message the command line can't hold is refused here, with a fix, rather than by the
    // system with "The filename or extension is too long" (#402).
    if let Err(e) = adapter.check_argv(&program, &args) {
        let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
        return nothing_done(&name);
    }
    let shown = FailureContext::new(&program, &args, text, remote.as_deref(), spec);
    // A builder turn may take hours and sit silent for long stretches: Ghidra's first look at a big
    // game, an engine build, or the person answering a question.
    let (turn, quiet) = if builder { (24 * 3600, 8 * 3600) } else { (30 * 60, 15 * 60) };
    let mut env = agent_env(builder.then_some(spec.command_limit), spec.deep);
    let tool_env = match &remote {
        None => adapter.mcp_env(&mcp, access),
        Some(host) => adapter.remote_tool_server(host, &mcp, access),
    };
    match tool_env {
        Ok(var) => env.extend(var),
        Err(e) => {
            let _ = tx.send(AgentEvent::Error { message: e.message, remediation: e.remediation, log: None });
            return nothing_done(&name);
        }
    }
    // Here the adapter's process runs the agent in its folder (`AgentAdapter::in_folder`); on
    // another computer over SSH it's the folder chosen there, else the agent keeps its own.
    // The sign-in check uses the same helper, so both read the same account.
    if remote.is_some() {
        env.extend(adapters::remote_folder_env(adapter.folder_var(), &spec.options));
    }
    if remote.is_some() {
        env.extend(adapter.remote_run_env());
    }
    let (prog, argv) = match &remote {
        Some(host) => ("ssh".to_string(), crate::ssh::ssh_line_args(host, remote_command(&program, args, &env))),
        None => (program.clone(), args),
    };
    let _ =
        tx.send(AgentEvent::Status { text: format!("Asking {}{}…", display_for(&agent), remote.as_ref().map(|h| format!(" on {h}")).unwrap_or_default()) });
    // Sessions earlier turns left behind when Takumi Anything was killed mid-turn (#1115). Off this
    // thread: a delete over SSH may wait on a host that's away.
    let records = spec.logs.as_deref().map(unfinished::dir_in);
    if let Some(dir) = records.clone() {
        let (adapters, tx3) = (spec.adapters.clone(), tx.clone());
        let _ = std::thread::Builder::new().name("unfinished-sessions".into()).spawn(move || {
            for text in unfinished::sweep(&dir, &adapters) {
                let _ = tx3.send(AgentEvent::Status { text });
            }
        });
    }
    // This turn's own session, recorded once the agent names it, for a sweep if we're killed.
    let records = records.filter(|_| adapter.discards_sessions());
    // Some once tried, recorded or not.
    let held: Arc<Mutex<Option<Option<unfinished::Held>>>> = Arc::new(Mutex::new(None));
    let (held2, agent2, program2, host2) = (held.clone(), agent.clone(), program.clone(), remote.clone());
    let parser = Arc::new(Mutex::new(StreamParser::new(adapter.clone())));
    let (p2, tx2, tx_err, lost2, failure2) = (parser.clone(), tx.clone(), tx.clone(), lost.clone(), failure.clone());
    let (stderr_parser, stderr_lost) = (parser.clone(), lost.clone());
    let failed_tools = Arc::new(AtomicBool::new(false));
    let (failed_tools2, failed_tools3) = (failed_tools.clone(), failed_tools.clone());
    let stop2 = stop.clone();
    // Set once the stream's own terminal event is parsed, so the process is stopped `RESULT_GRACE`
    // after rather than whenever it happens to exit (its own shutdown hooks aren't ours to wait on).
    let result_seen: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
    let (result_seen2, result_seen3) = (result_seen.clone(), result_seen.clone());
    let mut proc = (if remote.is_none() { adapter.process(&prog) } else { Process::new(&prog) })
        .args(&argv)
        .timeout(Duration::from_secs(spec.options.timeout_secs.unwrap_or(turn)))
        .idle_timeout(Duration::from_secs(quiet));
    for (k, v) in &env {
        proc = proc.env(k, v.as_str());
    }
    let mut proc = proc
        .stdout_cap(4 * 1024 * 1024)
        .cancel_when(move || {
            let seen: Option<std::time::Instant> = *result_seen3.lock().unwrap_or_else(PoisonError::into_inner);
            stop2.is_stopped() || failed_tools2.load(Ordering::SeqCst) || seen.is_some_and(|at| at.elapsed() >= RESULT_GRACE)
        })
        .on_stdout_line(move |l| {
            if failed_tools3.load(Ordering::SeqCst) {
                return;
            }
            let mut p = p2.lock().unwrap_or_else(PoisonError::into_inner);
            let events = p.line(l);
            if let (Some(dir), Some(id)) = (&records, &p.run_session) {
                let mut h = held2.lock().unwrap_or_else(PoisonError::into_inner);
                if h.is_none() {
                    *h = Some(unfinished::Held::record(dir, &unfinished::Entry::new(&agent2, &program2, host2.as_deref(), id)).ok());
                }
            }
            // Said before the error that follows it, so whoever reads the error can tell.
            if p.session_missing {
                lost2.store(true, Ordering::SeqCst);
            }
            if let Some(failed) = p.failure {
                *failure2.lock().unwrap_or_else(PoisonError::into_inner) = Some(failed);
                if failed.kind == FailureKind::ToolsUnavailable {
                    failed_tools3.store(true, Ordering::SeqCst);
                }
            }
            if p.saw_result {
                if p.result_line.is_none() {
                    p.result_line = Some(l.to_string());
                }
                let mut seen = result_seen2.lock().unwrap_or_else(PoisonError::into_inner);
                if seen.is_none() {
                    *seen = Some(std::time::Instant::now());
                }
            }
            for e in events {
                let _ = tx2.send(e);
            }
        })
        .on_stderr_line(move |l| {
            let mut p = stderr_parser.lock().unwrap_or_else(PoisonError::into_inner);
            let adapter = p.adapter.clone();
            let events = adapter.parse_stderr(&mut p, l);
            p.note(&events);
            if p.session_missing {
                stderr_lost.store(true, Ordering::SeqCst);
            }
            drop(p);
            for event in events {
                let _ = tx_err.send(event);
            }
            if !l.trim().is_empty() {
                let _ = tx_err.send(AgentEvent::Output { text: l.to_string() });
            }
        })
        .remediation(format!("Install {}, or choose its program in Settings → AI.", display_for(&agent)));
    if let Some(p) = spec.project.as_ref().filter(|_| remote.is_none()) {
        proc = proc.cwd(p);
    }
    if adapter.prompt_on_stdin() {
        proc = proc.stdin_bytes(adapter.stdin_text(&preamble, text));
    }
    let result = proc.run();
    let p = parser.lock().unwrap_or_else(PoisonError::into_inner);
    if p.session_missing {
        // The id it reported is the one it couldn't find: the next message starts a new session.
        *session.lock().unwrap_or_else(PoisonError::into_inner) = None;
    } else if let Some(id) = &p.session_id {
        *session.lock().unwrap_or_else(PoisonError::into_inner) = Some(id.clone());
    }
    // The stream already said the turn was done (its terminal `result` line): whatever ended the
    // process after that — our own cancellation once `RESULT_GRACE` passed, or a wall/idle
    // deadline that happened to fire in that same window — isn't a failure of the turn itself. A
    // genuine protocol failure (`p.failure`, handled above) and a deadline hit before any result
    // was parsed still are: this never excuses a turn that didn't finish.
    let ended_after_result = p.saw_result && matches!(result.as_ref().err().map(|e| e.code), Some(ErrorCode::Cancelled) | Some(ErrorCode::TimedOut));
    if p.failure.is_none() {
        let failed = match &result {
            Ok(out) if !out.success => Some(TurnFailure::process_exit(out.code)),
            Err(e) if e.code != ErrorCode::Cancelled && !ended_after_result => Some(TurnFailure::from_process(e)),
            _ => None,
        };
        *failure.lock().unwrap_or_else(PoisonError::into_inner) = failed;
    }
    let unfinished = match &result {
        Ok(out) => !out.success,
        Err(_) => true,
    };
    // #2431: the agent ended the turn cleanly, but its own count says it read and wrote nothing,
    // and its stream showed no text, tool call or error. Only typed facts decide it: an agent that
    // reports no count, a stop, a failure or a missing session never makes a turn empty.
    let clean_end = match &result {
        Ok(out) => out.success,
        Err(_) => ended_after_result,
    };
    let did_nothing = clean_end
        && p.usage_reported
        && p.input_tokens == 0
        && p.output_tokens == 0
        && !p.did_work
        && !p.said_error
        && !p.session_missing
        && p.failure.is_none()
        && !failed_tools.load(Ordering::SeqCst)
        && !stop.is_stopped();
    empty.store(did_nothing, Ordering::SeqCst);
    match result {
        // The protocol already named the required tool server. Stop the owned process without
        // replacing that useful error with the cancellation used to stop it.
        result if failed_tools.load(Ordering::SeqCst) => {
            let (out, error) = match &result {
                Ok(out) => (Some(out), None),
                Err(e) => (None, Some(e.message.as_str())),
            };
            if let Some(path) = shown.save_with(&agent, out, Some("Takumi Anything's tools did not start."), error).0 {
                let _ = tx.send(AgentEvent::Status { text: format!("The details are in {}", path.display()) });
            }
        }
        // It said why already, and there's nothing more in its output to keep.
        Ok(_) if p.session_missing => {}
        // An agent that said nothing of why gets the exit code and the end of its output as the
        // error. One that already sent an error (ZCode's "no model yet" with its fix) keeps it: a
        // run takes the turn's last error, so a later generic one would hide the fix.
        Ok(out) if !out.success && !p.saw_result && !p.said_error => {
            let _ = tx.send(shown.exit_event(&agent, &out));
        }
        Ok(out) if !out.success => {
            // The agent already said what went wrong; keep the rest for anyone looking into it.
            if let Some(path) = shown.save(&agent, Some(&out), None).0 {
                let _ = tx.send(AgentEvent::Status { text: format!("The details are in {}", path.display()) });
            }
        }
        // #2431: why an agent answers a turn with nothing isn't known, so the line that ended it
        // is kept for the next report.
        Ok(out) if did_nothing => {
            let kept = craft_anything_platform::Output {
                stdout: p.result_line.clone().unwrap_or_default().into_bytes(),
                stdout_tail: Vec::new(),
                stdout_truncated: false,
                ..out
            };
            let why = "The turn ended at once: the agent's own count was 0 tokens in and 0 out, with no text, tool call or error.";
            let (path, unsaved) = shown.save(&agent, Some(&kept), Some(why));
            if let Some(text) = path.map(|path| format!("The details are in {}", path.display())).or(unsaved) {
                let _ = tx.send(AgentEvent::Status { text });
            }
        }
        Ok(_) => {}
        // The stream already said the turn was done; it's that result, not this cancellation or
        // deadline, that ends the turn. Whatever kept the process itself running past that (a
        // shutdown hook, logging, cleanup) isn't ours to wait on or report as a stop or a failure.
        Err(_) if ended_after_result => {}
        Err(e) if e.code == craft_anything_evidence::ErrorCode::Cancelled => {
            let _ = tx.send(AgentEvent::Status { text: "Stopped.".into() });
        }
        Err(e) => {
            let _ = tx.send(shown.error_event(&agent, e));
        }
    }
    // #1115: a turn that didn't finish leaves its session marked as running, and the agent's
    // background service may pick it up later and carry on with nobody watching.
    let held = held.lock().unwrap_or_else(PoisonError::into_inner).take().flatten();
    let gone = match &p.run_session {
        Some(id) if unfinished => match adapter.discard_unfinished(&program, id, remote.as_deref()) {
            Ok(()) => true,
            Err(e) => {
                let fix = e.remediation.map(|r| format!(" {r}")).unwrap_or_default();
                let _ = tx.send(AgentEvent::Status { text: format!("Couldn't remove {}'s unfinished session {id}: {}.{fix}", display_for(&agent), e.message) });
                false
            }
        },
        _ => true,
    };
    // Kept (unlocked) when the delete failed, so a later sweep tries again.
    if gone && let Some(h) = held {
        h.done();
    }
    let cost_usd = p.cost_usd;
    AgentEvent::TurnDone {
        backend: name,
        input_tokens: p.input_tokens,
        output_tokens: p.output_tokens,
        tokens_unknown: false,
        cost_usd,
        cost_is_estimate: true,
    }
}

/// What was kept of an output stream for the log: its start and, when it was longer than its cap,
/// its end, where a program says why it stopped. Once the end is full, what came between them is
/// gone; until then it goes on where the start stops, which may be in the middle of a line.
fn kept_output(start: &[u8], end: &[u8]) -> Vec<u8> {
    let gap: &[u8] = if end.len() < craft_anything_platform::process::TAIL_KEEP { b"" } else { b"\n[... output left out here ...]\n" };
    [start, gap, end].concat()
}

/// What's needed to explain a failed CLI run: the command with the person's message left out, and
/// where to write the log.
struct FailureContext {
    command: String,
    check: String,
    program: String,
    host: Option<String>,
    backend: String,
    cwd: Option<PathBuf>,
    logs: Option<PathBuf>,
}

impl FailureContext {
    fn new(program: &str, args: &[String], message: &str, host: Option<&str>, spec: &CliSpec) -> Self {
        use craft_anything_platform::process::printable_command;
        let message = message.trim();
        let args: Vec<String> = args
            .iter()
            .map(|a| if !message.is_empty() && a.contains(message) { format!("[your message, {} characters]", message.chars().count()) } else { a.clone() })
            .collect();
        let local = printable_command(OsStr::new(program), &args);
        let (command, check) = match host {
            Some(h) => {
                let options = crate::ssh::SSH_OPTIONS.join(" ");
                (format!("ssh {options} -T {} -- {local}", crate::ssh::shell_quote(h)), crate::ssh::check_command(h, program))
            }
            None => (local, format!("{} --version", crate::ssh::shell_quote(program))),
        };
        FailureContext {
            command,
            check,
            program: program.to_string(),
            host: host.map(str::to_string),
            backend: spec.config.name.clone(),
            cwd: spec.project.clone().filter(|_| host.is_none()),
            logs: spec.logs.clone(),
        }
    }

    /// Why this run failed, when it was ssh (or the remote computer) that says so.
    fn ssh_failure(&self, out: &craft_anything_platform::Output) -> Option<crate::ssh::SshFailure> {
        let host = self.host.as_deref()?;
        crate::ssh::diagnose(host, &self.program, crate::ssh::is_git_server(host), out.code, &out.end_text())
    }

    /// Write the log. Returns its path, or what to tell the person when it couldn't be written.
    fn save(&self, agent: &str, out: Option<&craft_anything_platform::Output>, diagnosis: Option<&str>) -> (Option<PathBuf>, Option<String>) {
        self.save_with(agent, out, diagnosis, None)
    }

    fn save_with(
        &self,
        agent: &str,
        out: Option<&craft_anything_platform::Output>,
        diagnosis: Option<&str>,
        error: Option<&str>,
    ) -> (Option<PathBuf>, Option<String>) {
        let Some(dir) = &self.logs else { return (None, None) };
        let report = crate::failure_log::Report {
            what: format!("{} ({})", display_for(agent), self.backend),
            command: self.command.clone(),
            check: self.check.clone(),
            diagnosis: diagnosis.map(str::to_string),
            error: error.map(str::to_string),
            cwd: self.cwd.clone(),
            exit_code: out.and_then(|o| o.code),
            duration: out.map(|o| o.duration),
            stdout: out.map(|o| kept_output(&o.stdout, &o.stdout_tail)).unwrap_or_default(),
            stderr: out.map(|o| kept_output(&o.stderr, &o.stderr_tail)).unwrap_or_default(),
        };
        match crate::failure_log::write(dir, &report) {
            Ok(path) => {
                log::warn!("{} failed; details in {}", display_for(agent), path.display());
                (Some(path), None)
            }
            Err(e) => {
                log::warn!("couldn't write a failure log: {e}");
                (None, Some(format!("The details couldn't be saved: {e}")))
            }
        }
    }

    fn exit_event(&self, agent: &str, out: &craft_anything_platform::Output) -> AgentEvent {
        let name = display_for(agent);
        let plain = craft_anything_platform::process::nonzero_error_with(&name, out, Some(&self.command));
        let excerpt = craft_anything_platform::process::output_excerpt(&out.end_text());
        let (message, mut remediation) = match self.ssh_failure(out) {
            Some(f) => {
                let host = self.host.as_deref().unwrap_or_default();
                let said = if excerpt.is_empty() { String::new() } else { format!("\n\nssh printed:\n{excerpt}") };
                (format!("Couldn't run {name} on {host}: {}.", f.what), format!("{}{said}\n\nTo test it yourself, run:\n{}", f.fix, self.check))
            }
            None => (plain.message, plain.remediation.unwrap_or_default()),
        };
        let (log, unsaved) = self.save(agent, Some(out), Some(&message));
        if let Some(u) = unsaved {
            remediation.push_str(&format!("\n\n{u}"));
        }
        AgentEvent::Error { message, remediation: Some(remediation), log }
    }

    fn error_event(&self, agent: &str, e: ToolError) -> AgentEvent {
        let details = e.details.as_ref().map(ToString::to_string);
        let text = match details {
            Some(d) => format!("{}\n{d}", e.message),
            None => e.message.clone(),
        };
        let (log, unsaved) = self.save_with(agent, None, None, Some(&text));
        let remediation = match (e.remediation, unsaved) {
            (Some(r), Some(u)) => Some(format!("{r}\n\n{u}")),
            (r, u) => r.or(u),
        };
        AgentEvent::Error { message: e.message, remediation, log }
    }
}

impl Conversation for CliConversation {
    fn retry(&mut self, text: &str) {
        self.send_prompt(text, true);
    }

    fn last_failure(&self) -> Option<TurnFailure> {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session_id(&self) -> Option<String> {
        CliConversation::session_id(self)
    }

    /// Set by the last run (see `run_cli`) and cleared when the next message is sent.
    fn session_lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }

    /// Set by the last run (see `run_cli`) and cleared when the next message is sent.
    fn last_turn_empty(&self) -> bool {
        self.empty.load(Ordering::SeqCst)
    }

    /// Runs the message on a thread of its own; a message while one is running is refused with an
    /// error event. Every turn ends with `TurnDone`, a runner that panics or can't start included,
    /// and the conversation takes the next message before that's sent: whoever reads it may send
    /// the next message at once (a session that wasn't there is followed by a fresh start).
    fn send(&mut self, text: &str) {
        self.send_prompt(text, false);
    }

    fn poll(&mut self) -> Vec<AgentEvent> {
        self.rx.try_iter().collect()
    }

    /// Agent CLIs ask for approval through their own UI; our MCP server refuses consent-gated
    /// tools unless it was started with `--allow-run`.
    fn answer_consent(&mut self, _call_id: &str, _allow: bool) {}

    fn stop(&mut self) {
        self.stop.stop();
    }

    fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

impl Drop for CliConversation {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BackendKind;

    /// The Clean room label and lock follow the adapters' own refusals, nothing more.
    #[test]
    fn which_backends_hold_a_clean_room() {
        let backend = |kind, model: &str| crate::BackendConfig { name: model.into(), kind, model: model.into(), base_url: None, ssh_host: None, enabled: true };
        for deep_only in ["kimi-code", "grok", "aider"] {
            assert!(!holds_clean_room(&backend(crate::BackendKind::AgentCli, deep_only)), "{deep_only}");
        }
        for clean in ["opencode", "hermes"] {
            assert!(holds_clean_room(&backend(crate::BackendKind::AgentCli, clean)), "{clean}");
        }
        assert!(holds_clean_room(&backend(crate::BackendKind::OpenaiCompatible, "grok")), "an API model runs in our own loop");
    }
    /// #721: An agent's installer keeps its CLI in `bin/<build>/agent.exe` and moves it on every
    /// update; a backend set to the old path kept failing on a file that was gone.
    #[test]
    fn a_chosen_program_that_moved_with_an_update_is_found_again() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("Kimi/bin");
        let new = bin.join("build-2").join("kimi.exe");
        std::fs::create_dir_all(new.parent().unwrap()).unwrap();
        std::fs::write(&new, b"").unwrap();
        let gone = bin.join("build-1").join("kimi.exe");
        let config = |ssh: Option<&str>| BackendConfig {
            name: "Kimi".into(),
            kind: crate::BackendKind::AgentCli,
            model: "kimi".into(),
            base_url: None,
            ssh_host: ssh.map(str::to_string),
            enabled: true,
        };
        let chosen = |p: &Path| BackendOptions { command: Some(p.display().to_string()), ..Default::default() };
        // Look up with an empty search path and no desktop app, as on a machine with no agent
        // installed: the expectations below must not depend on the developer's own agent.
        let lookup = |c: &BackendConfig, o: &BackendOptions| program_in_with_desktop(c, o, Some(std::ffi::OsString::new()), |_| None);
        assert_eq!(lookup(&config(None), &chosen(&gone)).unwrap(), new.display().to_string(), "the same file in the newer build folder");
        assert_eq!(lookup(&config(None), &chosen(&new)).unwrap(), new.display().to_string(), "a path that's there is used as it is");
        let program = lookup(&config(None), &chosen(&gone)).unwrap();
        assert_eq!(replaced_program(&chosen(&gone), &program), Some(gone.display().to_string()), "the gone path is named");
        assert_eq!(replaced_program(&chosen(&new), &new.display().to_string()), None, "nothing replaced");
        assert_eq!(replaced_program(&BackendOptions::default(), "kimi"), None, "nothing saved");
        let bare = BackendOptions { command: Some("kimi.exe".into()), ..Default::default() };
        assert_eq!(replaced_program(&bare, "kimi"), None, "a bare name found as the same agent");
        let folder = new.parent().unwrap();
        assert_eq!(replaced_program(&chosen(folder), &new.display().to_string()), None, "a saved folder that's there isn't gone");
        assert_eq!(lookup(&config(Some("box")), &chosen(&gone)).unwrap(), gone.display().to_string(), "another computer's path isn't checked here");
        assert_eq!(lookup(&config(None), &BackendOptions::default()).unwrap(), "kimi", "nothing chosen: the usual name");
        // #467: a saved app bundle is never started; the usual name is looked up instead.
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Kimi.app");
        std::fs::create_dir_all(&bundle).unwrap();
        assert_eq!(lookup(&config(None), &chosen(&bundle)).unwrap(), "kimi", "an app bundle is not the program");
        assert_eq!(lookup(&config(Some("box")), &chosen(&bundle)).unwrap(), bundle.display().to_string(), "another computer's path isn't checked here");
        let bare = BackendOptions { command: Some("my-kimi".into()), ..Default::default() };
        assert_eq!(lookup(&config(None), &bare).unwrap(), "my-kimi", "a bare name is left to PATH");
    }

    /// #1111: when an OpenCode 1.x binary comes first on PATH and an OpenCode 2.x binary is later
    /// on PATH (or in the desktop app's CLI folder), skip 1.x and pick the 2.x program; when only
    /// 1.x is present, keep returning it so the run shows the clear 1.x refusal instead of
    /// reporting an unrelated error.
    #[test]
    fn opencode_lookup_skips_v1_to_find_v2_later_on_path_or_in_desktop_folder() {
        let d = tempfile::tempdir().unwrap();
        let write_fake = |dir: &Path, name: &str, help_line: &str, exit_code: i32| {
            std::fs::create_dir_all(dir).unwrap();
            let file = if cfg!(windows) { format!("{name}.cmd") } else { name.to_string() };
            let path = dir.join(file);
            let script = if cfg!(windows) {
                format!("@echo off\r\necho {help_line}\r\nexit /b {exit_code}\r\n")
            } else {
                format!("#!/bin/sh\nprintf '%s\\n' '{help_line}'\nexit {exit_code}\n")
            };
            std::fs::write(&path, script).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            path
        };

        let v1_dir = d.path().join("v1");
        let v2_dir = d.path().join("v2");
        let broken_dir = d.path().join("broken");
        let v1 = write_fake(&v1_dir, "opencode", "Usage: opencode run --format --title --auto", 0);
        let v2 = write_fake(&v2_dir, "opencode", "Usage: opencode run --format --standalone --auto", 0);
        let broken = write_fake(&broken_dir, "opencode", "node: command not found", 1);

        let path = |dirs: &[&Path]| std::env::join_paths(dirs).ok();
        let no_desktop = |_: &str| None;
        let opencode = BackendConfig {
            name: "OpenCode".into(),
            kind: crate::BackendKind::AgentCli,
            model: "opencode".into(),
            base_url: None,
            ssh_host: None,
            enabled: true,
        };
        let none = BackendOptions::default();

        // `is_opencode_name` matches bare OpenCode names only, never explicit paths or unrelated extensions.
        assert!(is_opencode_name("opencode") && is_opencode_name("OPENCODE") && is_opencode_name("opencode.cmd") && is_opencode_name("opencode.exe"));
        assert!(!is_opencode_name("opencode.bak"));
        assert!(!is_opencode_name(&v1.display().to_string()));
        let missing_explicit = d.path().join("missing").join(if cfg!(windows) { "opencode.exe" } else { "opencode" });
        assert_eq!(
            find_program_with_desktop(&missing_explicit.display().to_string(), path(&[&v2_dir]), Some(v2.clone()), OPENCODE_PROBE_TIMEOUT),
            None,
            "an explicit missing path must never fall back to the desktop CLI"
        );
        assert_eq!(
            find_program_with_desktop(&v1.display().to_string(), path(&[&v2_dir]), Some(v2.clone()), OPENCODE_PROBE_TIMEOUT),
            Some(v1.clone()),
            "an explicit existing v1 path must not be replaced with v2"
        );

        // PATH has 1.x before 2.x: discovery and execution both pick 2.x.
        assert_eq!(find_program_in("opencode", path(&[&v1_dir, &v2_dir])), Some(v2.clone()), "detection skips v1 for v2");
        let mut lookup = craft_anything_platform::which::Lookup::new(path(&[&v1_dir, &v2_dir]));
        assert_eq!(find_program_scan("opencode", &mut lookup, OPENCODE_PROBE_BUDGET), Some(v2.clone()), "a scan skips v1 for v2 too");
        assert_eq!(
            program_in_with_desktop(&opencode, &none, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(),
            v2.display().to_string(),
            "run skips v1 on PATH and returns full path to v2"
        );
        // Saved bare names ("opencode", "OPENCODE", and on Windows "opencode.cmd") skip v1 too.
        let bare = BackendOptions { command: Some("opencode".into()), ..Default::default() };
        assert_eq!(program_in_with_desktop(&opencode, &bare, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());
        if cfg!(windows) {
            let bare_cmd = BackendOptions { command: Some("opencode.cmd".into()), ..Default::default() };
            assert_eq!(program_in_with_desktop(&opencode, &bare_cmd, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());
        }

        // A missing saved path with no sibling falls back through `usual_program` to v2 on PATH.
        let gone_v1 = BackendOptions { command: Some(d.path().join("gone-ver").join("v1").join("opencode.exe").display().to_string()), ..Default::default() };
        assert_eq!(program_in_with_desktop(&opencode, &gone_v1, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());

        // PATH already has 2.x first: keep the bare command name.
        assert_eq!(find_program_in("opencode", path(&[&v2_dir, &v1_dir])), Some(v2.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&v2_dir, &v1_dir]), no_desktop).unwrap(), "opencode");

        // Broken launcher before 2.x picks 2.x; without 2.x, search order is preserved so
        // `[v1, broken]` keeps v1 (triggers 1.x refusal) and `[broken, v1]` keeps broken.
        assert_eq!(find_program_in("opencode", path(&[&broken_dir, &v2_dir])), Some(v2.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&broken_dir, &v2_dir]), no_desktop).unwrap(), v2.display().to_string());
        assert_eq!(find_program_in("opencode", path(&[&v1_dir, &broken_dir])), Some(v1.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&v1_dir, &broken_dir]), no_desktop).unwrap(), "opencode");
        assert_eq!(find_program_in("opencode", path(&[&broken_dir, &v1_dir])), Some(broken.clone()));

        // Only 1.x on PATH: keep v1 so the run's
        // required_flags check gives the dedicated OpenCode 1.x refusal.
        assert_eq!(find_program_in("opencode", path(&[&v1_dir])), Some(v1.clone()));
        assert_eq!(program_in_with_desktop(&opencode, &none, path(&[&v1_dir]), no_desktop).unwrap(), "opencode");

        // An explicitly chosen full path to 1.x stays untouched.
        let explicit_v1 = BackendOptions { command: Some(v1.display().to_string()), ..Default::default() };
        assert_eq!(program_in_with_desktop(&opencode, &explicit_v1, path(&[&v1_dir, &v2_dir]), no_desktop).unwrap(), v1.display().to_string());

        // PATH has only 1.x, while the desktop app's off-PATH CLI is 2.x: pick the desktop 2.x CLI.
        let desktop_dir = d.path().join("desktop");
        let desktop_v2 = write_fake(&desktop_dir, "opencode-cli", "Usage: opencode run --format --standalone --auto", 0);
        assert_eq!(find_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v2.clone()), OPENCODE_PROBE_TIMEOUT), Some(desktop_v2.clone()));
        assert_eq!(usual_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v2.clone())).unwrap(), Some(desktop_v2.display().to_string()));

        // PATH has 1.x and the desktop CLI is also 1.x: keep the first PATH entry so the dedicated
        // 1.x refusal still fires rather than a generic missing-program error.
        let desktop_v1 = write_fake(&d.path().join("desktop-v1"), "opencode-cli", "Usage: opencode run --format --title --auto", 0);
        assert_eq!(find_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v1.clone()), OPENCODE_PROBE_TIMEOUT), Some(v1.clone()));
        assert_eq!(usual_program_with_desktop("opencode", path(&[&v1_dir]), Some(desktop_v1)).unwrap(), Some("opencode".to_string()));

        // Deduplication: when the desktop path (or a duplicate PATH entry with different case on
        // Windows) resolves to the same single file, no probe runs at all.
        let single_dir = d.path().join("single-counted");
        let single_log = d.path().join("single-runs.log");
        let write_counted = |dir: &Path, log: &Path, help_line: &str, exit_code: i32| {
            std::fs::create_dir_all(dir).unwrap();
            let file = if cfg!(windows) { "opencode.cmd" } else { "opencode" };
            let path = dir.join(file);
            let script = if cfg!(windows) {
                format!("@echo off\r\necho x>>\"{}\"\r\necho {help_line}\r\nexit /b {exit_code}\r\n", log.display())
            } else {
                format!("#!/bin/sh\necho x >> '{}'\nprintf '%s\\n' '{help_line}'\nexit {exit_code}\n", log.display())
            };
            std::fs::write(&path, script).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            path
        };
        let single = write_counted(&single_dir, &single_log, "Usage: opencode run --format --title --auto", 0);
        let alt_single = if cfg!(windows) { PathBuf::from(single.to_string_lossy().to_ascii_uppercase()) } else { single.clone() };
        assert_eq!(find_program_with_desktop("opencode", path(&[&single_dir, &single_dir]), Some(alt_single), OPENCODE_PROBE_TIMEOUT), Some(single));
        assert!(!single_log.exists(), "a single deduplicated candidate must not spawn a probe");

        // Caching & invalidation: repeated multi-candidate lookups reuse cached results, while an
        // in-place upgrade (changing size/mtime) invalidates the cache and picks the upgraded file.
        let c1_dir = d.path().join("cached-1");
        let c2_dir = d.path().join("cached-2");
        let c1_log = d.path().join("c1-runs.log");
        let c2_log = d.path().join("c2-runs.log");
        let _c1 = write_counted(&c1_dir, &c1_log, "Usage: opencode run --format --title", 0);
        let c2 = write_counted(&c2_dir, &c2_log, "Usage: opencode run --format --standalone", 0);
        assert_eq!(find_program_in("opencode", path(&[&c1_dir, &c2_dir])), Some(c2.clone()));
        assert_eq!(find_program_in("opencode", path(&[&c1_dir, &c2_dir])), Some(c2));
        let c1_runs = std::fs::read_to_string(&c1_log).unwrap_or_default().lines().count();
        let c2_runs = std::fs::read_to_string(&c2_log).unwrap_or_default().lines().count();
        assert_eq!((c1_runs, c2_runs), (1, 1), "second lookup must hit cache instead of respawning probes");

        // Upgrade c1 in place to 2.x (longer help text changes file size): cache invalidates.
        let c1 = write_counted(&c1_dir, &c1_log, "Usage: opencode run --format --standalone --auto --extra", 0);
        assert_eq!(find_program_in("opencode", path(&[&c1_dir, &c2_dir])), Some(c1));
        assert_eq!(std::fs::read_to_string(&c1_log).unwrap_or_default().lines().count(), 2, "upgraded candidate is re-probed once");

        // Inconclusive probes (`None`, such as a broken launcher) are never cached.
        let inc_dir = d.path().join("inconclusive");
        let inc_log = d.path().join("inc-runs.log");
        let inc = write_counted(&inc_dir, &inc_log, "node: command not found", 1);
        assert_eq!(find_program_in("opencode", path(&[&inc_dir, &v1_dir])), Some(inc.clone()));
        assert_eq!(find_program_in("opencode", path(&[&inc_dir, &v1_dir])), Some(inc));
        assert_eq!(std::fs::read_to_string(&inc_log).unwrap_or_default().lines().count(), 2, "inconclusive probes must not be cached");

        // Extensioned bare OpenCode names (e.g. saved `opencode.cmd` on Windows) still expand
        // across PATHEXT so a later `opencode.exe` or `opencode.bat` v2 installation is found.
        if cfg!(windows) {
            let cmd_v1_dir = d.path().join("ext-cmd-v1");
            let bat_v2_dir = d.path().join("ext-bat-v2");
            let exe_v2_dir = d.path().join("ext-exe-v2");
            std::fs::create_dir_all(&cmd_v1_dir).unwrap();
            std::fs::create_dir_all(&bat_v2_dir).unwrap();
            std::fs::create_dir_all(&exe_v2_dir).unwrap();
            let cmd_v1 = cmd_v1_dir.join("opencode.cmd");
            let bat_v2 = bat_v2_dir.join("opencode.bat");
            let exe_v2 = exe_v2_dir.join("opencode.exe");
            std::fs::write(&cmd_v1, "@echo off\r\necho Usage: opencode run --format --title\r\nexit /b 0\r\n").unwrap();
            std::fs::write(&bat_v2, "@echo off\r\necho Usage: opencode run --format --standalone\r\nexit /b 0\r\n").unwrap();
            std::fs::write(&exe_v2, b"").unwrap();
            let saved_cmd = BackendOptions { command: Some("opencode.cmd".into()), ..Default::default() };
            assert_eq!(
                program_in_with_desktop(&opencode, &saved_cmd, path(&[&cmd_v1_dir, &bat_v2_dir]), no_desktop).unwrap(),
                bat_v2.display().to_string(),
                "saved opencode.cmd expands PATHEXT to find v2 under another extension"
            );
            let ext_path = path(&[&cmd_v1_dir, &exe_v2_dir]);
            let collected = opencode_candidates("opencode.cmd", &mut |name| craft_anything_platform::which::which_in(name, ext_path.clone()), None);
            assert_eq!(collected, vec![cmd_v1.clone(), exe_v2.clone()], "saved opencode.cmd collects later opencode.exe");
            let picked = pick_opencode_candidate_with(collected, OPENCODE_PROBE_BUDGET, std::time::Instant::now, |p, _| Some(p == exe_v2));
            assert_eq!(picked, Some(exe_v2), "saved opencode.cmd picks v2 opencode.exe");
        }
    }

    /// #1111: multi-candidate OpenCode probing enforces a shared total budget across candidates
    /// (passing only the remaining time to each probe) so discovery stays inside `detect_all`'s
    /// 1.5 s window and falls back to the first candidate in search order when the budget runs out.
    #[test]
    fn opencode_candidate_probing_enforces_shared_total_budget() {
        use std::cell::Cell;
        let t0 = std::time::Instant::now();
        let clock = Cell::new(t0);
        let c1 = PathBuf::from("v1/opencode");
        let c2 = PathBuf::from("v2-slow/opencode");
        let c3 = PathBuf::from("v2-unreached/opencode");

        // Budget 900 ms: c1 spends 800 ms (v1), c2 gets only 100 ms remaining and times out, c3
        // is never probed, and selection falls back to c1 (search order).
        let mut seen_timeouts = Vec::new();
        let picked = pick_opencode_candidate_with(
            vec![c1.clone(), c2.clone(), c3.clone()],
            Duration::from_millis(900),
            || clock.get(),
            |cand, timeout| {
                seen_timeouts.push((cand.to_path_buf(), timeout));
                if cand == c1 {
                    clock.set(clock.get() + Duration::from_millis(800));
                    Some(false)
                } else {
                    clock.set(clock.get() + timeout);
                    None
                }
            },
        );
        assert_eq!(picked, Some(c1.clone()), "exhausted budget falls back to first candidate");
        assert_eq!(seen_timeouts, vec![(c1.clone(), Duration::from_millis(900)), (c2.clone(), Duration::from_millis(100))]);

        // Within budget: c1 spends 400 ms (v1), c2 gets 500 ms remaining and confirms v2.
        clock.set(t0);
        let mut seen_within = Vec::new();
        let picked = pick_opencode_candidate_with(
            vec![c1.clone(), c2.clone()],
            Duration::from_millis(900),
            || clock.get(),
            |cand, timeout| {
                seen_within.push((cand.to_path_buf(), timeout));
                if cand == c1 {
                    clock.set(clock.get() + Duration::from_millis(400));
                    Some(false)
                } else {
                    clock.set(clock.get() + Duration::from_millis(100));
                    Some(true)
                }
            },
        );
        assert_eq!(picked, Some(c2.clone()), "v2 confirmed within shared budget wins");
        assert_eq!(seen_within, vec![(c1, Duration::from_millis(900)), (c2, Duration::from_millis(500))]);
    }

    /// Over SSH our environment doesn't reach the other computer, so limits go in the remote command.
    #[test]
    fn an_agent_over_ssh_gets_its_env_on_the_other_computer() {
        let env = agent_env(Some(std::time::Duration::from_secs(7200)), false);
        let line = remote_command("kimi", vec!["-p".into(), "it's".into()], &env);
        assert!(line.starts_with("env ") && line.contains(" kimi -p "), "{line}");
        assert_eq!(crate::ssh::ssh_line_args("box", line.clone()).pop(), Some(line));
    }

    #[test]
    fn a_folder_over_ssh_is_in_the_other_computers_home() {
        let set = |v: &str| remote_command("kimi", vec![], &[("AGENT_HOME", v.to_string())]);
        assert_eq!(set("~/.kimi-work"), "env AGENT_HOME=\"$HOME\"/.kimi-work kimi");
        assert_eq!(set("~/Kimi work"), "env AGENT_HOME=\"$HOME\"/'Kimi work' kimi");
        assert_eq!(set("~"), "env AGENT_HOME=\"$HOME\" kimi");
        assert_eq!(set("/srv/kimi/a b"), "env 'AGENT_HOME=/srv/kimi/a b' kimi");
        assert_eq!(set("/x/~/$(rm)"), "env 'AGENT_HOME=/x/~/$(rm)' kimi");
    }

    /// Explicit OpenCode picks run natively, where the tool server comes through inline config.
    #[test]
    fn explicit_opencode_picks_run_natively_with_our_tools() {
        let adapter = adapter_for("opencode");
        let defaults = BackendOptions { acp: Some(true), ..Default::default() };
        assert!(selected_acp_args(adapter.as_ref(), "opencode", &defaults).is_some());
        for (model, thinking) in [(Some("test/model"), None), (None, Some(crate::Effort::High)), (Some("test/model"), Some(crate::Effort::Xhigh))] {
            for acp in [false, true] {
                let options = BackendOptions { cli_model: model.map(str::to_string), cli_thinking: thinking, acp: Some(acp), ..Default::default() };
                assert!(selected_acp_args(adapter.as_ref(), "opencode", &options).is_none());
                assert!(adapter.check_native_options(&options, None).is_ok());
            }
        }
        let mcp = McpCommand { command: "takumi-anything-cli".into(), args: vec![], notes: None };
        assert!(adapter.mcp_env(&mcp, Access::Build).unwrap().is_some());
    }

    /// Saved usual names share desktop lookup for every agent, while SSH names remain remote.
    #[test]
    fn saved_bare_agent_names_share_the_usual_lookup() {
        let empty = std::env::join_paths(std::iter::empty::<&Path>()).ok();
        for (model, program, _) in KNOWN {
            let mut config =
                BackendConfig { name: "Agent test".into(), kind: BackendKind::AgentCli, model: (*model).into(), base_url: None, ssh_host: None, enabled: true };
            let options = BackendOptions { command: Some((*program).into()), ..Default::default() };
            assert_eq!(
                program_in(&config, &options, empty.clone()).unwrap(),
                program_in(&config, &BackendOptions::default(), empty.clone()).unwrap(),
                "{model}"
            );
            config.ssh_host = Some("test-host".into());
            assert_eq!(program_in(&config, &options, empty.clone()).unwrap(), *program, "SSH never resolves a local desktop CLI");
        }
    }

    /// #1060: OpenCode's desktop app keeps its CLI in its own folder, as `opencode-cli.exe`.
    #[test]
    fn a_cli_inside_its_desktop_app_is_found() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(desktop_cli("opencode", Some(d.path())), None, "not installed");
        assert_eq!(desktop_cli("opencode", None), None, "not Windows");
        let cli = d.path().join(IN_DESKTOP_APP[0].1);
        std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
        std::fs::write(&cli, b"").unwrap();
        assert_eq!(desktop_cli("opencode", Some(d.path())), Some(cli));
        assert_eq!(desktop_cli("kimi", Some(d.path())), None, "only the agents listed");
    }

    /// #1781: ZCode's program is its desktop app, found only when its headless runtime is there.
    #[test]
    fn zcode_is_found_only_with_its_headless_runtime() {
        let d = tempfile::tempdir().unwrap();
        let (_, exe, needs) = IN_DESKTOP_APP.iter().find(|(id, _, _)| *id == "zcode").copied().unwrap();
        assert_eq!(desktop_cli("zcode", Some(d.path())), None, "not installed");
        let app = d.path().join(exe);
        std::fs::create_dir_all(app.parent().unwrap()).unwrap();
        std::fs::write(&app, b"").unwrap();
        assert_eq!(desktop_cli("zcode", Some(d.path())), None, "an app without zcode.cjs has no headless mode");
        let runtime = d.path().join(needs.unwrap());
        std::fs::create_dir_all(runtime.parent().unwrap()).unwrap();
        std::fs::write(&runtime, b"").unwrap();
        assert_eq!(desktop_cli("zcode", Some(d.path())), Some(app));
        assert_eq!(desktop_cli("zcode", None), None, "not Windows");
    }

    const UNFINISHED_CHILD_ENV: &str = "CRAFT_ANYTHING_TEST_UNFINISHED_CHILD";

    /// The stand-in agent of `a_stopped_turn_discards_its_session`: it names its session in
    /// OpenCode's format, then finishes or hangs as told. Run as an ordinary test, it does nothing.
    #[test]
    fn unfinished_child() {
        let Some(how) = std::env::var_os(UNFINISHED_CHILD_ENV) else { return };
        // On a line of its own: libtest has already written "test … ... " without a line break.
        println!("\n{}", json!({"type":"text","sessionID":"ses_child","part":{"text":"working"}}));
        std::io::Write::flush(&mut std::io::stdout()).unwrap();
        if how == "hang" {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    /// #1115: a turn stopped part-way removes the session it started, so the agent's background
    /// service can't pick it up again; a turn that finishes leaves its session alone.
    #[test]
    fn a_stopped_turn_discards_its_session() {
        struct StandIn {
            how: &'static str,
            discarded: Arc<Mutex<Vec<String>>>,
        }
        impl AgentAdapter for StandIn {
            /// Register the fixture without replacing any built-in agent.
            fn ids(&self) -> &'static [&'static str] {
                &["test-unfinished"]
            }
            /// Run only `unfinished_child` in this test program.
            fn args(&self, _cx: &ArgsCx) -> Vec<String> {
                ["--exact", "--test-threads=1", "--nocapture", "cli_agents::tests::unfinished_child"].map(String::from).to_vec()
            }
            fn streams_json(&self) -> bool {
                true
            }
            /// Tell the child how to behave (the runner hands the agent this variable).
            fn mcp_env(&self, _mcp: &McpCommand, _access: Access) -> Result<Option<(&'static str, String)>, ToolError> {
                Ok(Some((UNFINISHED_CHILD_ENV, self.how.to_string())))
            }
            /// Read the stream as OpenCode's adapter does.
            fn parse(&self, p: &mut StreamParser, v: &Value) -> Vec<AgentEvent> {
                adapters::OpenCode.parse(p, v)
            }
            /// It stands in for an agent whose sessions are deleted.
            fn discards_sessions(&self) -> bool {
                true
            }
            /// Record what would be deleted.
            fn discard_unfinished(&self, _program: &str, id: &str, _host: Option<&str>) -> Result<(), ToolError> {
                self.discarded.lock().unwrap_or_else(PoisonError::into_inner).push(id.to_string());
                Ok(())
            }
        }
        for (how, stopped) in [("hang", true), ("finish", false)] {
            let discarded = Arc::new(Mutex::new(Vec::new()));
            let config = BackendConfig {
                name: "Test".into(),
                kind: BackendKind::AgentCli,
                model: "test-unfinished".into(),
                base_url: None,
                ssh_host: None,
                enabled: true,
            };
            let options = BackendOptions { command: Some(std::env::current_exe().unwrap().display().to_string()), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, None);
            let logs = tempfile::tempdir().unwrap();
            spec.logs = Some(logs.path().to_path_buf());
            spec.adapters.register(Arc::new(StandIn { how, discarded: discarded.clone() }));
            let mut c = CliConversation::new(spec);
            c.send("go");
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let mut all = Vec::new();
            while !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                assert!(std::time::Instant::now() < deadline, "{how}: no TurnDone: {all:?}");
                let got = c.poll();
                // Stopped once it's working, as Pause does.
                if stopped && got.iter().any(|e| matches!(e, AgentEvent::TextDelta { .. })) {
                    c.stop();
                }
                all.extend(got);
                std::thread::sleep(Duration::from_millis(10));
            }
            let want: &[&str] = if stopped { &["ses_child"] } else { &[] };
            assert_eq!(*discarded.lock().unwrap_or_else(PoisonError::into_inner), want, "{how}: {all:?}");
            // Its record of the session goes once the session is deleted or finished.
            let left = std::fs::read_dir(unfinished::dir_in(logs.path())).map(|rd| rd.flatten().count());
            assert_eq!(left.ok(), Some(0), "{how}: the session was recorded, then its record removed");
        }
    }

    /// Validation failures finish exactly once, preserving cancellation status and other error details.
    #[test]
    fn cancelled_model_validation_reports_stopped_and_other_failures_stay_errors() {
        struct RefusedModel(ErrorCode);
        impl AgentAdapter for RefusedModel {
            /// Register the fixture without replacing any built-in agent.
            fn ids(&self) -> &'static [&'static str] {
                &["test-validation"]
            }
            /// Fail the test if a rejected model reaches command construction.
            fn args(&self, _cx: &ArgsCx) -> Vec<String> {
                panic!("failed validation must not start the agent")
            }
            /// Return the selected validation failure without performing I/O.
            fn validate_model(&self, _config: &BackendConfig, _options: &BackendOptions, _directory: Option<&Path>, _stop: &Stop) -> Result<(), ToolError> {
                Err(ToolError::new(self.0, "Validation stopped").with_remediation("Reload the models."))
            }
        }
        for code in [ErrorCode::Cancelled, ErrorCode::BadInput, ErrorCode::TimedOut] {
            let config = BackendConfig {
                name: "Test".into(),
                kind: BackendKind::AgentCli,
                model: "test-validation".into(),
                base_url: None,
                ssh_host: None,
                enabled: true,
            };
            let mut spec = CliSpec::new(config, BackendOptions::default(), false, None);
            spec.adapters.register(Arc::new(RefusedModel(code)));
            let mut conversation = CliConversation::new(spec);
            conversation.send("test");
            let events: Vec<_> = (0..2).map(|_| conversation.rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
            assert!(!conversation.is_busy(), "the next message is accepted before TurnDone");
            assert!(conversation.poll().is_empty(), "exactly one terminal event");
            if code == ErrorCode::Cancelled {
                assert!(matches!(events.as_slice(), [AgentEvent::Status { text }, AgentEvent::TurnDone { .. }] if text == "Stopped."), "{events:?}");
            } else {
                assert!(
                    matches!(events.as_slice(), [AgentEvent::Error { message, remediation: Some(help), log: None }, AgentEvent::TurnDone { .. }]
                    if message == "Validation stopped" && help == "Reload the models."),
                    "{events:?}"
                );
            }
            assert!(
                matches!(events.last(), Some(AgentEvent::TurnDone {
                backend, input_tokens: 0, output_tokens: 0, tokens_unknown: false, cost_usd: None, cost_is_estimate: false,
            }) if backend == "Test"),
                "{events:?}"
            );
        }
    }

    fn mcp() -> McpCommand {
        McpCommand { command: "/opt/ca/takumi-anything-cli".into(), args: vec!["mcp".into(), "--project".into(), "/p/x.cany".into()], notes: None }
    }

    #[test]
    fn gemini_long_prompt_goes_in_on_stdin() {
        // npm starts Gemini CLI through `gemini.cmd`, where cmd.exe allows 8,191 characters.
        let gemini = adapter_for("gemini-cli");
        let prompt = "x".repeat(40_831);
        let o = BackendOptions { cli_model: Some("gemini-2.5-pro".into()), ..Default::default() };
        let a = build_args(gemini.as_ref(), &o, &prompt, "P:", &mcp(), None, Access::Analyse);
        assert!(gemini.prompt_on_stdin(), "gemini must read its message from stdin");
        assert_eq!(gemini.stdin_text("P:", &prompt), format!("P:{prompt}"), "the whole message, preamble first");
        assert!(!a.iter().any(|x| x.contains(&prompt) || x.contains("P:")), "{a:?}");
        assert!(a.iter().map(|x| x.len() + 1).sum::<usize>() < 4096, "argv stays short");
        // Gemini CLI appends `-p` to stdin; empty, it adds nothing but keeps the run headless.
        assert_eq!(&a[a.len() - 2..], &["-p".to_string(), String::new()]);
        assert!(a.windows(2).any(|w| w[0] == "-m" && w[1] == "gemini-2.5-pro"));
        assert!(a.windows(2).any(|w| w[0] == "--output-format" && w[1] == "stream-json"));
    }

    fn failed(code: i32, stderr: &str) -> craft_anything_platform::Output {
        craft_anything_platform::Output {
            code: Some(code),
            success: false,
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            stdout_tail: Vec::new(),
            stderr_tail: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            duration: Duration::from_millis(400),
        }
    }

    fn failed_with_tail(code: i32, head: &str, tail: &str) -> craft_anything_platform::Output {
        craft_anything_platform::Output {
            code: Some(code),
            success: false,
            stdout: Vec::new(),
            stderr: head.as_bytes().to_vec(),
            stdout_tail: Vec::new(),
            stderr_tail: tail.as_bytes().to_vec(),
            stdout_truncated: false,
            stderr_truncated: true,
            duration: Duration::from_millis(400),
        }
    }

    fn context(host: Option<&str>, logs: Option<PathBuf>) -> FailureContext {
        let config = BackendConfig {
            name: "Mine".into(),
            kind: BackendKind::AgentCli,
            model: "gemini-cli".into(),
            base_url: None,
            ssh_host: host.map(str::to_string),
            enabled: true,
        };
        let spec = CliSpec { logs, ..CliSpec::new(config, BackendOptions::default(), false, None) };
        let args = ["-p".to_string(), "PRE private plans for my app".to_string(), "--verbose".to_string()];
        FailureContext::new("gemini", &args, "private plans for my app", host, &spec)
    }

    #[test]
    fn a_failed_ssh_run_says_what_happened_and_saves_a_log() {
        let dir = tempfile::tempdir().unwrap();
        let ev = context(Some("github.com"), Some(dir.path().to_path_buf())).exit_event("gemini-cli", &failed(255, "exec request failed on channel 0\n"));
        let AgentEvent::Error { message, remediation, log } = ev else { panic!("not an error") };
        let help = remediation.unwrap();
        assert!(message.contains("Couldn't run Gemini CLI on github.com: github.com is a git server"), "{message}");
        assert!(help.contains("exec request failed on channel 0") && help.contains("ssh -o BatchMode=yes -T github.com -- gemini --version"), "{help}");
        assert!(!help.contains("by hand") && !help.contains("below"), "{help}");
        let text = std::fs::read_to_string(log.unwrap()).unwrap();
        for part in ["Exit code: 255", "exec request failed on channel 0", "git server", "gemini --version", "--verbose", "[your message, 24 characters]"] {
            assert!(text.contains(part), "{part} is missing from:\n{text}");
        }
        assert!(!text.contains("private plans"), "the message stays out of the log:\n{text}");
    }

    /// A truncated SSH failure is diagnosed and quoted from its end, not its kept head.
    #[test]
    fn a_truncated_ssh_failure_is_read_from_its_end() {
        let ev = context(Some("github.com"), None)
            .exit_event("gemini-cli", &failed_with_tail(255, "warning: lots of noise\n", "exec request failed on channel 0\n"));
        let AgentEvent::Error { message, remediation, .. } = ev else { panic!("not an error") };
        assert!(message.contains("github.com is a git server"), "{message}");
        let help = remediation.unwrap();
        assert!(help.contains("exec request failed on channel 0"), "{help}");
    }

    /// The log is where to look once the error on screen isn't enough, and the reason a long run
    /// stopped is in the last lines it printed. A line is only broken up where some of it is gone.
    #[test]
    fn a_failure_log_holds_the_end_of_an_output_longer_than_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let full = format!("{}\nthe last event\n", "x".repeat(craft_anything_platform::process::TAIL_KEEP));
        let out = craft_anything_platform::Output {
            stdout: b"the first event".to_vec(),
            stdout_tail: full.into_bytes(),
            ..failed_with_tail(1, "a warning\nwhy it", " stopped\n")
        };
        let log = context(None, Some(dir.path().to_path_buf())).save("gemini-cli", Some(&out), None).0.unwrap();
        let text = std::fs::read_to_string(log).unwrap();
        assert!(text.contains("a warning\nwhy it stopped\n"), "nothing is missing from the errors:\n{text}");
        let line_of = |said: &str| text.lines().position(|l| l.contains(said)).unwrap_or_else(|| panic!("no {said:?} in the log"));
        assert!(line_of("the first event") + 1 < line_of("xxx"), "the gap is marked between them");
        assert!(line_of("xxx") < line_of("the last event"));
    }

    #[test]
    fn a_failed_local_run_shows_its_output_and_command() {
        let dir = tempfile::tempdir().unwrap();
        let ev = context(None, Some(dir.path().to_path_buf())).exit_event("gemini-cli", &failed(3, "first\nreal reason\n"));
        let AgentEvent::Error { message, remediation, log } = ev else { panic!("not an error") };
        let help = remediation.unwrap();
        assert!(message.contains("exit code 3: real reason"), "{message}");
        assert!(help.contains("first\nreal reason") && help.contains("gemini -p '[your message, 24 characters]' --verbose"), "{help}");
        assert!(log.is_some());
    }

    #[test]
    fn without_a_log_folder_nothing_is_written_and_a_failed_write_is_reported() {
        let ev = context(None, None).exit_event("gemini-cli", &failed(1, "x"));
        assert!(matches!(ev, AgentEvent::Error { log: None, .. }));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, "").unwrap();
        let AgentEvent::Error { remediation, log, .. } = context(None, Some(file)).exit_event("gemini-cli", &failed(1, "x")) else { panic!("not an error") };
        assert!(log.is_none());
        assert!(remediation.unwrap().contains("The details couldn't be saved"));
    }

    #[test]
    fn mcp_command_carries_project_inbox_and_notes() {
        assert!(McpCommand::local_or_remote(true, None, Some(PathBuf::from("/p/inbox"))).notes.is_none(), "a remote builder can't reach this computer's files");
        let m = McpCommand::local_or_remote(false, Some("/p/inv.cany".into()), Some("/p/inbox".into()));
        assert!(m.args.windows(2).any(|w| w[0] == "--inbox" && w[1] == "/p/inbox"));
        assert!(!McpCommand::local_or_remote(true, None, Some("/p/inbox".into())).args.contains(&"--inbox".to_string()));
    }

    /// #564: chats take their access from the mode, as builds and questions do.
    #[test]
    fn a_run_gets_its_access_from_what_it_is_and_the_mode() {
        assert_eq!(access_for(false, true, false), Access::Analyse);
        assert_eq!(access_for(false, false, false), Access::CleanRoomAnalyse);
        assert_eq!(access_for(true, true, false), Access::Build);
        assert_eq!(access_for(true, false, false), Access::CleanRoomBuild);
        assert_eq!(access_for(false, true, true), Access::Question);
        assert_eq!(access_for(false, false, true), Access::CleanRoomQuestion);
        assert_eq!(access_for(true, false, true), Access::CleanRoomQuestion);
    }

    /// #564: an ACP chat in Clean room refuses the agent's own reads, writes, commands and fetches
    /// instead of putting them to the person.
    #[test]
    fn a_clean_room_acp_chat_refuses_the_agents_own_actions() {
        let approve = acp::clean_room_chat_approver();
        for tool in ["Read", "Write", "Bash", "Cmd", "Shell", "WebFetch"] {
            assert!(!approve(tool, &serde_json::json!({"file_path": "/original/secret.txt"})), "{tool}");
        }
        assert!(approve("TodoWrite", &serde_json::Value::Null));
    }

    #[test]
    fn only_read_only_agents_answer_questions() {
        assert!(adapter_for("kimi-code").answers_questions() && adapter_for("copilot").answers_questions() && adapter_for("grok").answers_questions());
        assert!(!adapter_for("gemini-cli").answers_questions() && !adapter_for("aider").answers_questions() && !adapter_for("opencode").answers_questions());
    }

    #[test]
    fn mcp_for_sets_mode_and_tool_flags() {
        let spec = |deep, builder: bool| CliSpec {
            deep,
            builder: builder.then(|| Builder { investigation: None, inbox: PathBuf::from("/p/inbox") }),
            ..CliSpec::new(
                BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, ssh_host: None, enabled: true },
                BackendOptions::default(),
                false,
                None,
            )
        };
        let args = |deep, builder| mcp_for(&spec(deep, builder), false).args;
        assert!(args(true, true).contains(&"--all-tools".to_string()) && args(true, true).contains(&"--deep".to_string()));
        assert!(!args(false, true).contains(&"--all-tools".to_string()) && args(false, true).contains(&"--clean-room".to_string()));
        assert!(args(true, false).contains(&"--deep".to_string()) && !args(true, false).contains(&"--all-tools".to_string()));
        assert!(args(false, false).contains(&"--clean-room".to_string()));
    }

    #[test]
    fn parses_gemini_stream() {
        let mut g = StreamParser::new(adapter_for("gemini-cli"));
        let ev: Vec<_> = [
            json!({"type":"message","role":"assistant","content":"Hi","delta":true}),
            json!({"type":"tool_use","tool_name":"takumi-anything__core_targets_list","tool_id":"x","parameters":{}}),
            json!({"type":"tool_result","tool_id":"x","status":"error","output":"boom"}),
        ]
        .iter()
        .flat_map(|l| g.line(&l.to_string()))
        .collect();
        assert!(matches!(&ev[1], AgentEvent::ToolStarted { tool, .. } if tool == "core_targets_list"));
        assert!(matches!(&ev[2], AgentEvent::ToolFinished { ok: false, .. }));
    }

    /// CodeRabbit review on #1426: `saw_result` alone now decides whether a lingering process
    /// counts as a finished turn (`run_cli`'s `RESULT_GRACE`), so a `result` event that itself
    /// reports failure must still fail the turn, not quietly succeed. Documented stream-json only
    /// ever ends a run with `result` on success (a failure is its own `error` event instead), but
    /// this is defensive: if a non-"success" status is ever sent on `result`, it must not be
    /// silently swallowed the way an unrecognised field would be.
    #[test]
    fn a_gemini_result_that_reports_failure_still_fails_the_turn() {
        let mut p = StreamParser::new(adapter_for("gemini-cli"));
        let ev = p.line(&json!({"type":"result","status":"error","error":"the model refused the request"}).to_string());
        assert!(p.saw_result, "a result line always marks the stream's turn as done");
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("the model refused the request"))), "{ev:?}");
        // An ordinary successful result still reports nothing extra.
        let mut ok = StreamParser::new(adapter_for("gemini-cli"));
        let ev = ok.line(&json!({"type":"result","status":"success","stats":{"input_tokens":1,"output_tokens":1}}).to_string());
        assert!(ok.saw_result && ev.is_empty(), "{ev:?}");
    }

    #[cfg(unix)]
    #[test]
    fn generic_cli_runs_through_owned_process_and_streams_text() {
        // `echo` stands in for an unknown agent CLI: prompt via argv, stdout as text.
        let spec = CliSpec::new(
            BackendConfig { name: "Echo".into(), kind: BackendKind::AgentCli, model: "echo".into(), base_url: None, ssh_host: None, enabled: true },
            BackendOptions::default(),
            true,
            None,
        );
        let mut c = CliConversation::new(spec);
        c.send("hello there");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        let text: String = all.iter().filter_map(|e| if let AgentEvent::TextDelta { text } = e { Some(text.clone()) } else { None }).collect();
        assert!(text.contains("hello there"), "{all:?}");
        assert!(text.contains("Request"), "preamble is passed too");
    }

    #[cfg(unix)]
    #[test]
    fn a_retry_uses_the_adapter_selected_after_checking_required_flags() {
        retry_after_checking_flags(true);
    }

    #[cfg(unix)]
    #[test]
    fn a_first_retry_waits_for_the_actual_adapter_selection() {
        retry_after_checking_flags(false);
    }

    #[cfg(unix)]
    fn retry_after_checking_flags(send_first: bool) {
        use std::os::unix::fs::PermissionsExt;
        for supported in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join("agy");
            let help = if supported { "--output-format stream-json" } else { "old command options" };
            let script = format!(
                "#!/bin/sh\nd=$(dirname \"$0\")\nif [ \"$1\" = --help ]; then echo '{help}'; exit 0; fi\nprintf '%s\\n' \"$@\" > \"$d/argv\"\necho run >> \"$d/runs\"\nexit 7\n"
            );
            std::fs::write(&program, script).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let config = BackendConfig {
                name: "Antigravity".into(),
                kind: BackendKind::AgentCli,
                model: "antigravity".into(),
                base_url: None,
                ssh_host: None,
                enabled: true,
            };
            let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, None);
            spec.preamble = Some("P:".into());
            spec.resume = Some("saved".into());
            let mut c = CliConversation::new(spec);
            let finish = |c: &mut CliConversation| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut all = Vec::new();
                while !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                    assert!(std::time::Instant::now() < deadline, "no TurnDone: {all:?}");
                    all.extend(c.poll());
                    std::thread::sleep(Duration::from_millis(10));
                }
                all
            };
            let original = "Build the requested blue header.";
            if send_first {
                c.send(original);
                let first = finish(&mut c);
                assert!(first.iter().any(|e| matches!(e, AgentEvent::Error { .. })), "{first:?}");
            }
            c.retry(original);
            let retried = finish(&mut c);
            assert_eq!(retried.iter().any(|e| matches!(e, AgentEvent::Status { text } if text.contains("plain adapter"))), !supported);
            let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
            let expected = format!("P:{}", if supported { crate::failure::CONTINUE_TURN } else { original });
            assert_eq!(argv.lines().last(), Some(expected.as_str()), "supported={supported}: {argv}");
            assert_eq!(argv.contains("--conversation\nsaved\n"), supported, "{argv}");
            assert_eq!(std::fs::read_to_string(dir.path().join("runs")).unwrap(), if send_first { "run\nrun\n" } else { "run\n" });
        }
    }

    /// #402 for Aider: a stand-in `aider` finds the whole message (preamble first) in the file
    /// `--message-file` names, for a short message and one longer than Windows' command line, and
    /// the file is gone once the run is over.
    #[cfg(unix)]
    #[test]
    fn aider_reads_its_message_from_a_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("aider");
        let script = r#"#!/bin/sh
d=$(dirname "$0")
if [ "$1" = "--help" ]; then echo "--message-file --message --no-fancy-input --no-git"; exit 0; fi
printf '%s\n' "$@" > "$d/argv"
while [ $# -gt 1 ]; do if [ "$1" = "--message-file" ]; then cp "$2" "$d/message"; echo "$2" > "$d/file"; fi; shift; done
"#;
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        for prompt in ["q".to_string(), "x".repeat(40_831)] {
            let config =
                BackendConfig { name: "Aider".into(), kind: BackendKind::AgentCli, model: "aider".into(), base_url: None, ssh_host: None, enabled: true };
            let options = BackendOptions { command: Some(program.display().to_string()), cli_model: Some("deepseek/deepseek-r1".into()), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, None);
            // Aider's reads can't be checked, so only a Deep run starts it.
            spec.deep = true;
            spec.preamble = Some("P:".into());
            let mut c = CliConversation::new(spec);
            c.send(&prompt);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut all = Vec::new();
            while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                all.extend(c.poll());
                std::thread::sleep(Duration::from_millis(10));
            }
            let message = std::fs::read_to_string(dir.path().join("message")).unwrap_or_default();
            let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap_or_default();
            assert!(message == format!("P:{prompt}"), "the whole message, preamble first: {all:?}");
            assert!(!argv.contains("P:") && !argv.lines().any(|l| l == "--message"), "{argv}");
            let file = std::fs::read_to_string(dir.path().join("file")).unwrap_or_default();
            assert!(!file.trim().is_empty() && !Path::new(file.trim()).exists(), "the message file is removed after the run: {file}");
        }
    }

    #[test]
    fn a_message_file_holds_the_message_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let file = MessageFile::write(dir.path(), "P:make a game").unwrap();
        let other = MessageFile::write(dir.path(), "another run").unwrap();
        assert_ne!(file.0, other.0, "two runs at once get two files");
        assert_eq!(std::fs::read_to_string(&file.0).unwrap(), "P:make a game");
        let path = file.0.clone();
        drop(file);
        assert!(!path.exists(), "removed when the run is over");
        std::fs::write(dir.path().join("a-file"), "").unwrap();
        assert!(MessageFile::write(&dir.path().join("a-file"), "x").is_none(), "a folder that can't be written: the message goes in argv");
    }

    /// A stand-in `gemini.cmd`, started the way npm installs Gemini CLI on Windows, gets the whole
    /// message (preamble first) on stdin and only short options in argv, for a normal message and
    /// for one longer than cmd.exe's 8,191 characters. Its stdin goes to `stdin_echo_child`.
    #[cfg(windows)]
    #[test]
    fn gemini_cmd_reads_its_message_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("gemini.cmd");
        let exe = std::env::current_exe().unwrap();
        let script = format!(
            "@echo off\r\nif \"%~1\"==\"--help\" (echo --output-format stream-json& exit /b 0)\r\necho %*> \"%~dp0argv\"\r\nset {STDIN_ECHO_ENV}=%~dp0stdin\r\n\"{}\" --exact --test-threads=1 cli_agents::tests::stdin_echo_child >nul\r\necho {{\"type\":\"result\",\"stats\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\r\n",
            exe.display()
        );
        std::fs::write(&program, script).unwrap();
        for prompt in ["q".to_string(), "x".repeat(40_831)] {
            let _ = std::fs::remove_file(dir.path().join("stdin"));
            let config =
                BackendConfig { name: "Gemini".into(), kind: BackendKind::AgentCli, model: "gemini-cli".into(), base_url: None, ssh_host: None, enabled: true };
            let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, None);
            spec.preamble = Some("P:".into());
            let mut c = CliConversation::new(spec);
            c.send(&prompt);
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let mut all = Vec::new();
            while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                all.extend(c.poll());
                std::thread::sleep(Duration::from_millis(10));
            }
            let stdin = std::fs::read_to_string(dir.path().join("stdin")).unwrap_or_default();
            let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap_or_default();
            assert_eq!(stdin.len(), prompt.len() + 2, "{all:?}");
            assert!(stdin == format!("P:{prompt}"), "the whole message, preamble first");
            assert!(!argv.contains("P:"), "{argv}");
            assert!(argv.trim_end().ends_with("-p \"\""), "{argv}");
        }
    }

    /// The desktop Harness uses a custom batch launcher rather than an npm shim. Exercise the
    /// real conversation runner through such a launcher, with no installed agent or network.
    #[cfg(windows)]
    #[test]
    fn dsh_cmd_receives_multiline_and_long_tasks_on_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("dsh.cmd");
        let exe = std::env::current_exe().unwrap().display().to_string().replace('%', "%%");
        let script = format!(
            "@echo off\r\nsetlocal DisableDelayedExpansion\r\n\
             if \"%~1\"==\"--help\" (echo --profile& exit /b 0)\r\n\
             if not \"%~5\"==\"\" exit /b 2\r\n\
             echo %*> \"%~dp0argv\"\r\n\
             set \"{STDIN_ECHO_ENV}=%~dp0stdin\"\r\n\
             \"{exe}\" --exact --test-threads=1 cli_agents::tests::stdin_echo_child >nul\r\n\
             if errorlevel 1 exit /b 1\r\n\
             echo DSH_STDIN_FIXTURE_OK\r\n"
        );
        std::fs::write(&program, script).unwrap();
        let cases = [
            ("Instructions:\r\n", "-question?\r\n中文 %PATH% & ^ \"quoted\"\n\n".to_string()),
            ("", "--not-a-flag\n".to_string()),
            ("Instructions:\n", format!("{}\nlast line\n", "x".repeat(40_831))),
        ];
        for (preamble, prompt) in cases {
            let _ = std::fs::remove_file(dir.path().join("stdin"));
            let config =
                BackendConfig { name: "DSH fixture".into(), kind: BackendKind::AgentCli, model: "dsh".into(), base_url: None, ssh_host: None, enabled: true };
            let options = BackendOptions { command: Some(program.display().to_string()), timeout_secs: Some(20), ..Default::default() };
            let mut spec = CliSpec::new(config, options, false, Some(dir.path().to_path_buf()));
            spec.preamble = Some(preamble.into());
            spec.builder = Some(Builder { investigation: None, inbox: dir.path().join("inbox") });
            let mut c = CliConversation::new(spec);
            c.send(&prompt);
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let mut events = Vec::new();
            while std::time::Instant::now() < deadline && !events.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
                events.extend(c.poll());
                std::thread::sleep(Duration::from_millis(10));
            }
            c.stop();
            assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })), "{events:?}");
            assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })), "{events:?}");
            assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta { text } if text.contains("DSH_STDIN_FIXTURE_OK"))), "{events:?}");
            assert_eq!(std::fs::read(dir.path().join("stdin")).unwrap(), format!("{preamble}{prompt}").as_bytes());
            let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
            assert!(argv.starts_with("--profile headless --patch "), "{argv}");
            assert!(!argv.trim_end().ends_with(" -"), "old Harness versions would run a literal dash: {argv}");
            assert!(!argv.contains(&prompt), "task text must not appear in argv");
        }
    }

    const STDIN_ECHO_ENV: &str = "CRAFT_ANYTHING_TEST_STDIN_ECHO";

    /// Not a test on its own: when run as the child of the test above, writes its stdin to the
    /// file it's told to.
    #[test]
    fn stdin_echo_child() {
        if let Some(path) = std::env::var_os(STDIN_ECHO_ENV) {
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut got).unwrap();
            std::fs::write(path, got).unwrap();
        }
    }

    /// Whoever reads `TurnDone` may send the next message at once (a session that wasn't there is
    /// followed by a fresh start), so the conversation takes it before the turn is said to be
    /// done. The race this prevents lasts nanoseconds, too short to catch from outside, so the
    /// order is checked where it's made.
    #[test]
    fn a_turn_is_said_to_be_done_only_once_the_next_message_can_be_taken() {
        let busy = AtomicBool::new(true);
        let mut sent = None;
        end_turn(&busy, nothing_done("Kimi"), |e| {
            assert!(!busy.load(Ordering::SeqCst), "TurnDone sent while still busy");
            sent = Some(e);
        });
        assert!(matches!(sent, Some(AgentEvent::TurnDone { .. })));
    }

    /// Message after message, each turn ends with `TurnDone`, with nothing refused as "still
    /// working" when the next is sent the moment the last is done.
    #[cfg(unix)]
    #[test]
    fn the_next_message_is_taken_as_soon_as_a_turn_is_done() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("gemini");
        let reply = r#"{"type":"result","status":"success","stats":{"input_tokens":1,"output_tokens":1},"session_id":"s1"}"#;
        std::fs::write(
            &program,
            format!("#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"--output-format stream-json\"; exit 0; fi\ncat >/dev/null\necho '{reply}'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config =
            BackendConfig { name: "Gemini".into(), kind: BackendKind::AgentCli, model: "gemini-cli".into(), base_url: None, ssh_host: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        for round in 0..25 {
            c.send("go");
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut events = Vec::new();
            loop {
                let got = c.poll();
                let done = got.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. }));
                events.extend(got);
                if done {
                    assert!(!c.is_busy(), "round {round}: the turn was said to be done while still busy");
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "round {round}: no TurnDone: {events:?}");
                std::hint::spin_loop();
            }
            assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })), "round {round}: {events:?}");
        }
    }

    /// A fake agent that prints the turn's `result` line, then hangs well past it (standing in
    /// for a shutdown hook or cleanup step that got stuck after the turn was done).
    #[cfg(unix)]
    fn hangs_after_its_result(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let program = dir.join("gemini");
        let reply = r#"{"type":"result","status":"success","stats":{"input_tokens":1,"output_tokens":1},"session_id":"s1"}"#;
        // `exec`: sleep replaces the shell rather than running as its child, so the group kill
        // that ends this stand-in doesn't depend on also reaching a grandchild process.
        std::fs::write(
            &program,
            format!("#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo \"--output-format stream-json\"; exit 0; fi\necho '{reply}'\nexec sleep 20\n"),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[cfg(windows)]
    fn hangs_after_its_result(dir: &std::path::Path) -> PathBuf {
        let program = dir.join("gemini.cmd");
        let reply = r#"{"type":"result","status":"success","stats":{"input_tokens":1,"output_tokens":1},"session_id":"s1"}"#;
        std::fs::write(
            &program,
            format!("@echo off\r\nif \"%1\"==\"--help\" (echo --output-format stream-json & exit /b 0)\r\necho {reply}\r\nping -n 21 127.0.0.1 >nul\r\n"),
        )
        .unwrap();
        program
    }

    /// A turn whose stream already said it was done (the `result` line) must not stay "Building"
    /// for as long as the process takes to actually exit: a shutdown hook or cleanup step that
    /// hangs after that line isn't ours to wait on. Without `RESULT_GRACE`, this test would see no
    /// `TurnDone` until the fake CLI's 20 s sleep ends; with it, `TurnDone` arrives within seconds.
    #[test]
    fn a_turn_already_said_done_ends_without_waiting_for_the_process_to_exit() {
        let dir = tempfile::tempdir().unwrap();
        let program = hangs_after_its_result(dir.path());
        let config =
            BackendConfig { name: "Gemini".into(), kind: BackendKind::AgentCli, model: "gemini-cli".into(), base_url: None, ssh_host: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut spec = CliSpec::new(config, options, false, None);
        // A short, single-line preamble: on Windows, a `.cmd` stand-in can't take the real
        // multi-line default (a batch file's arguments can't carry a newline), which is beside
        // the point of this test either way.
        spec.preamble = Some("P:".into());
        let mut c = CliConversation::new(spec);
        c.send("go");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        loop {
            let got = c.poll();
            let done = got.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. }));
            events.extend(got);
            if done {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no TurnDone within {RESULT_GRACE:?} of the result line: {events:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        let bad = |e: &AgentEvent| matches!(e, AgentEvent::Error { .. }) || matches!(e, AgentEvent::Status { text } if text == "Stopped.");
        assert!(!events.iter().any(bad), "{events:?}");
    }

    /// PR #1426 review: a wall deadline shorter than `RESULT_GRACE` can fire before our own grace
    /// period does, even though the stream already parsed the terminal result. That race must
    /// still count as the turn completing, not as a retryable failure (a builder could otherwise
    /// retry a turn that had already finished).
    #[test]
    fn a_wall_deadline_during_result_grace_still_counts_as_done() {
        let dir = tempfile::tempdir().unwrap();
        let program = hangs_after_its_result(dir.path());
        let config =
            BackendConfig { name: "Gemini".into(), kind: BackendKind::AgentCli, model: "gemini-cli".into(), base_url: None, ssh_host: None, enabled: true };
        // Shorter than RESULT_GRACE: the result is parsed almost at once, but the process (asleep
        // for 20 s) is still alive when this deadline, not our own grace period, ends the run.
        let options = BackendOptions { command: Some(program.display().to_string()), timeout_secs: Some(2), ..Default::default() };
        let mut spec = CliSpec::new(config, options, false, None);
        spec.preamble = Some("P:".into());
        let mut c = CliConversation::new(spec);
        c.send("go");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        loop {
            let got = c.poll();
            let done = got.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. }));
            events.extend(got);
            if done {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no TurnDone: {events:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        let bad = |e: &AgentEvent| matches!(e, AgentEvent::Error { .. }) || matches!(e, AgentEvent::Status { text } if text == "Stopped.");
        assert!(!events.iter().any(bad), "a result parsed before the wall deadline must not be reported as a failure: {events:?}");
    }

    /// #91: a Mac app with no CLI beside it reached Gemini CLI, which stopped with a stack trace.
    #[test]
    fn a_missing_or_broken_helper_is_said_plainly() {
        let stop = CancelToken::default();
        let none = cli_can_start(None, &stop).unwrap_err();
        assert!(none.message.contains("takumi-anything-cli") && none.message.contains("missing"), "{none:?}");
        assert!(none.remediation.as_deref().is_some_and(|r| r.contains("Install the latest")), "{none:?}");

        let dir = tempfile::tempdir().unwrap();
        let gone = cli_can_start(Some(&dir.path().join("takumi-anything-cli")), &stop).unwrap_err();
        assert!(gone.message.contains("wouldn't start"), "{gone:?}");
        assert!(gone.remediation.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_is_judged_by_whether_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let helper = |name: &str, script: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, script).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let stop = CancelToken::default();
        assert!(cli_can_start(Some(&helper("good", "#!/bin/sh\necho 1.0\n")), &stop).is_ok());
        let bad = cli_can_start(Some(&helper("bad", "#!/bin/sh\nexit 3\n")), &stop).unwrap_err();
        assert!(bad.message.contains("exited with code 3"), "{bad:?}");
    }

    /// Stopping a build doesn't wait for a helper that hangs, and reads as stopped, not as broken.
    #[cfg(unix)]
    #[test]
    fn stopping_ends_the_check_of_a_hung_helper() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let hung = dir.path().join("hung");
        std::fs::write(&hung, "#!/bin/sh\nexec sleep 25\n").unwrap();
        std::fs::set_permissions(&hung, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stop = CancelToken::default();
        let stopper = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stopper.cancel();
        });
        let began = std::time::Instant::now();
        let e = cli_can_start(Some(&hung), &stop).unwrap_err();
        assert_eq!(e.code, ErrorCode::Cancelled, "{e:?}");
        assert!(began.elapsed() < Duration::from_secs(10), "it waited for the helper: {:?}", began.elapsed());
    }

    /// Agents that are never handed the tool server build without the helper.
    #[test]
    fn only_agents_handed_the_tool_server_need_the_helper() {
        // Aider is handed no tool server, so it needs no helper; it still needs a model or key
        // before it runs (#72), which its own tests cover.
        let aider = BackendOptions { cli_model: Some("deepseek/deepseek-r1".into()), ..Default::default() };
        for (agent, options) in [("gemini-cli", BackendOptions::default()), ("aider", aider), ("no-such-agent", BackendOptions::default())] {
            assert!(check_builder_tools(adapter_for(agent).as_ref(), agent, &options, Path::new("."), &CancelToken::default()).is_ok(), "{agent}");
        }
    }

    #[test]
    fn missing_cli_is_a_clear_error() {
        let spec = CliSpec::new(
            BackendConfig {
                name: "Nope".into(),
                kind: BackendKind::AgentCli,
                model: "no-such-agent-cli-xyz".into(),
                base_url: None,
                ssh_host: None,
                enabled: true,
            },
            BackendOptions::default(),
            false,
            None,
        );
        let mut c = CliConversation::new(spec);
        c.send("x");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("isn't installed"))), "{all:?}");
    }

    /// #1111: OpenCode 1.x's `run --help` lists no `--standalone` and rejects it, so the turn is
    /// stopped with the fix before the program runs (it would print its usage and fail).
    #[cfg(unix)]
    #[test]
    fn opencode_1_is_refused_before_it_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("opencode");
        let ran = dir.path().join("ran");
        // OpenCode 1.x's help, and a run of it that leaves a mark so the test sees it happened.
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = run ] && [ \"$2\" = --help ]; then printf '%s\\n' '--format --title --auto'; exit 0; fi\ntouch '{}'\nexit 1\n",
            ran.display()
        );
        std::fs::write(&program, &script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config =
            BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, ssh_host: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        c.send("What does this program do?");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            all.iter().any(|e| matches!(
                e,
                AgentEvent::Error { message, remediation: Some(fix), .. }
                    if message.contains("OpenCode 1.x") && fix.contains("@opencode/cli")
            )),
            "{all:?}"
        );
        let said = |w: &str| all.iter().any(|e| matches!(e, AgentEvent::Status { text } if text.contains(w)));
        assert!(!said("trying it anyway"), "{all:?}");
        assert!(!ran.exists(), "OpenCode 1.x ran anyway: {all:?}");

        // Updated in place to OpenCode 2: the next turn checks again and runs it.
        let v2 = dir.path().join("opencode-v2");
        std::fs::write(&v2, script.replace("--format --title --auto", "--format --standalone")).unwrap();
        std::fs::set_permissions(&v2, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&v2, &program).unwrap();
        let all = one_turn(&mut c, "And now?");
        assert!(!all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("1.x"))), "{all:?}");
        assert!(ran.exists(), "OpenCode 2 didn't run: {all:?}");
    }

    /// A help probe that fails without printing usage (a broken launcher) isn't taken for
    /// OpenCode 1.x: the run goes on and shows its own failure.
    #[cfg(unix)]
    #[test]
    fn a_failed_help_probe_is_not_called_version_1() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("opencode");
        std::fs::write(&program, "#!/bin/sh\necho 'env: node: No such file or directory' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config =
            BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, ssh_host: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        let all = one_turn(&mut c, "What does this program do?");
        assert!(!all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("1.x"))), "{all:?}");
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Status { text } if text.contains("trying it anyway"))), "{all:?}");
    }

    /// Sends `text` and collects the turn's events up to its end. Only the Unix tests use it.
    #[cfg(unix)]
    fn one_turn(c: &mut CliConversation, text: &str) -> Vec<AgentEvent> {
        c.send(text);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        all
    }

    /// A help that couldn't be read (here, no program) isn't taken for OpenCode 1.x: the run goes
    /// on to say the program is missing.
    #[test]
    fn a_missing_opencode_is_not_called_version_1() {
        let config =
            BackendConfig { name: "OpenCode".into(), kind: BackendKind::AgentCli, model: "opencode".into(), base_url: None, ssh_host: None, enabled: true };
        let options = BackendOptions { command: Some("no-such-opencode-xyz".into()), ..Default::default() };
        let mut c = CliConversation::new(CliSpec::new(config, options, false, None));
        c.send("What does this program do?");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("isn't installed"))), "{all:?}");
        assert!(!all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("1.x"))), "{all:?}");
    }

    /// A fork's own agent: JSON lines of `{"say": …}`, registered under its id.
    struct EchoAgent;
    impl AgentAdapter for EchoAgent {
        fn ids(&self) -> &'static [&'static str] {
            &["echo-agent"]
        }
        fn args(&self, cx: &ArgsCx) -> Vec<String> {
            vec!["--json".into(), cx.prompt.to_string()]
        }
        fn parse(&self, _p: &mut StreamParser, v: &Value) -> Vec<AgentEvent> {
            v.get("say").and_then(Value::as_str).map(|t| AgentEvent::TextDelta { text: t.into() }).into_iter().collect()
        }
    }

    #[test]
    fn a_registered_adapter_drives_its_agent_and_unknown_ones_get_plain() {
        let mut reg = AgentAdapters::built_in();
        reg.register(Arc::new(EchoAgent));
        let echo = reg.for_agent("echo-agent");
        assert_eq!(build_args(echo.as_ref(), &BackendOptions::default(), "hi", "", &mcp(), None, Access::Analyse), ["--json", "hi"]);
        let mut p = StreamParser::new(echo);
        assert!(matches!(p.line(r#"{"say":"hello"}"#).as_slice(), [AgentEvent::TextDelta { text }] if text == "hello"));
        // Unknown agents stream their output as text; the built-ins keep their own adapters.
        assert!(!reg.for_agent("no-such-agent").streams_json());
        assert!(reg.for_agent("antigravity").resumes() && !reg.for_agent("no-such-agent").resumes());
        // Registering an adapter for an existing id replaces that one.
        reg.register(Arc::new(EchoAgent));
        assert_eq!(
            format!("{reg:?}"),
            r#"["gemini-cli", "opencode", "antigravity", "hermes", "maki", "aider", "copilot", "grok", "dsh", "devin", "kimi-code", "zcode", "echo-agent"]"#
        );
    }

    #[test]
    fn copilot_defaults_to_local_acp_without_changing_other_agents() {
        let config =
            BackendConfig { name: "Copilot".into(), kind: BackendKind::AgentCli, model: "copilot".into(), base_url: None, ssh_host: None, enabled: true };
        let mut spec = CliSpec::new(config, BackendOptions::default(), false, None);
        assert!(acp_for(&spec).is_some());
        assert_eq!(program_for("copilot"), "copilot");
        assert_eq!(display_for("copilot"), "GitHub Copilot");
        spec.options.acp = Some(false);
        assert!(acp_for(&spec).is_none());
        spec.options.acp = Some(true);
        spec.config.ssh_host = Some("build-machine".into());
        assert!(acp_for(&spec).is_none());
        spec.config.ssh_host = None;
        spec.options.acp = None;
        spec.config.model = "gemini-cli".into();
        assert!(acp_for(&spec).is_none());
        spec.options.acp = Some(true);
        assert!(acp_for(&spec).is_some());
        spec.question = true;
        assert!(acp_for(&spec).is_none());
        spec.config.model = "copilot".into();
        assert!(acp_for(&spec).is_some());
    }

    /// A remote host runs whichever takumi-anything-cli it has, of any release. Every release, from
    /// 0.1.0 on, knows the global `--deep` and `--clean-room` and applies them in `mcp`, and has
    /// `mcp --all-tools`, so a remote tool server gets only those. A flag outside them needs the remote CLI checked first, or an older one
    /// stops the build at its first tool. Of our own variables the remote side gets only
    /// `CRAFT_ANYTHING_AGENT`, which no release up to 0.5.0 reads (R2.8 keeps that open).
    #[test]
    fn a_remote_tool_server_gets_only_flags_every_release_knows() {
        use craft_anything_engine::{TargetKind, target::TargetContext};
        for deep in [false, true] {
            for builder in [false, true] {
                let config = BackendConfig {
                    name: "Remote".into(),
                    kind: BackendKind::AgentCli,
                    model: "opencode".into(),
                    base_url: None,
                    ssh_host: Some("build-box".into()),
                    enabled: true,
                };
                let mut spec = CliSpec::new(config, BackendOptions::default(), false, Some(PathBuf::from("/p/investigation")));
                spec.deep = deep;
                spec.builder = builder.then(|| Builder { investigation: Some(PathBuf::from("/p/investigation")), inbox: PathBuf::from("/p/inbox") });
                spec.targets = vec![TargetContext { path: PathBuf::from("/p/original.bin"), sha256: "0".repeat(64), kind: TargetKind::Elf, raw: None }];
                let mcp = mcp_for(&spec, true);
                assert_eq!(mcp.command, "takumi-anything-cli", "the remote PATH's");
                assert!(mcp.args.iter().all(|a| ["mcp", "--deep", "--clean-room", "--all-tools"].contains(&a.as_str())), "{deep} {builder}: {:?}", mcp.args);
                assert!(mcp.args.contains(&if deep { "--deep" } else { "--clean-room" }.to_string()), "the run's mode, whatever the remote settings say");
            }
        }
        for builder in [false, true] {
            let ours: Vec<&str> = agent_env(builder.then_some(std::time::Duration::from_secs(7200)), false)
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| name.starts_with("CRAFT_"))
                .collect();
            assert_eq!(ours, [craft_anything_engine::AGENT_ENV]);
            // The value is the run's mode: only a Deep run lets our CLI inside the agent go Deep.
            for deep in [false, true] {
                let env = agent_env(builder.then_some(std::time::Duration::from_secs(7200)), deep);
                let value = env.iter().find(|(name, _)| *name == craft_anything_engine::AGENT_ENV).map(|(_, v)| std::ffi::OsString::from(v));
                let mode = craft_anything_engine::cli_run_mode(value.as_deref(), Some(true));
                assert_eq!(mode.deep_for_run, Some(deep), "{builder} {deep}: {value:?}");
            }
        }
    }

    /// A host without the helper is told apart from a failed connection: the fix is to install it
    /// or put it on the PATH ssh sessions use.
    #[cfg(unix)]
    #[test]
    fn a_host_without_the_helper_is_told_to_install_it() {
        let empty = tempfile::tempdir().unwrap();
        let out = craft_anything_platform::Process::new("/bin/sh")
            .args(["-c", adapters::REMOTE_CHECK_LINE])
            .env_clear()
            .env("PATH", empty.path())
            .timeout(std::time::Duration::from_secs(5))
            .run()
            .unwrap();
        assert_eq!(out.code, Some(127));
        let err = adapters::remote_failure("build-box", &out);
        assert!(err.message.contains("takumi-anything-cli wasn't found on build-box"), "{}", err.message);
        assert!(err.remediation.unwrap_or_default().contains("PATH"));
    }

    /// Agents with remote tool servers ask the host for the helper first, as local runs check it here.
    #[cfg(unix)]
    #[test]
    fn a_remote_builder_checks_the_hosts_tool_server_first() {
        let agent = "opencode";
        let err = adapter_for(agent).check_remote_tool_server("no-such-host.invalid", &CancelToken::default()).expect_err(agent);
        assert_eq!(err.code, ErrorCode::EngineMissing, "{agent}: {}", err.message);
    }

    #[test]
    fn mcp_target_handoff_is_bounded_and_keeps_the_active_target_last() {
        use craft_anything_engine::{TargetKind, target::TargetContext};
        let directory = tempfile::tempdir().unwrap();
        for count in [0, 128, 129, 130] {
            let config =
                BackendConfig { name: "Test".into(), kind: BackendKind::AgentCli, model: "copilot".into(), base_url: None, ssh_host: None, enabled: true };
            let mut spec = CliSpec::new(config, BackendOptions::default(), false, None);
            spec.targets = (0..count)
                .map(|index| TargetContext {
                    path: directory.path().join(format!("target-{index}")),
                    sha256: format!("{index:064x}"),
                    kind: TargetKind::Elf,
                    raw: None,
                })
                .collect();
            let command = mcp_for(&spec, false);
            let shared: Vec<TargetContext> =
                command.args.windows(2).filter(|pair| pair[0] == "--target").map(|pair| serde_json::from_str(&pair[1]).unwrap()).collect();
            assert_eq!(shared.len(), count.min(128));
            assert_eq!(
                shared.iter().map(|target| &target.path).collect::<Vec<_>>(),
                spec.targets.iter().skip(count.saturating_sub(128)).map(|target| &target.path).collect::<Vec<_>>()
            );
            assert_eq!(shared.last().map(|target| &target.path), spec.targets.last().map(|target| &target.path));
            assert!(!mcp_for(&spec, true).args.iter().any(|argument| argument == "--target"));
        }
    }

    #[test]
    fn copilot_never_falls_back_to_native_or_ssh_execution() {
        for host in [None, Some("build-machine".to_string())] {
            let config =
                BackendConfig { name: "Copilot".into(), kind: BackendKind::AgentCli, model: "copilot".into(), base_url: None, ssh_host: host, enabled: true };
            let options = BackendOptions { acp: Some(false), command: Some("no-such-copilot-xyz".into()), ..Default::default() };
            let spec = CliSpec::new(config, options, false, None);
            let (sender, receiver) = std::sync::mpsc::channel();
            let state = RunState { session: Arc::default(), verified: Arc::default(), lost: Arc::default(), failure: Arc::default(), empty: Arc::default() };
            let done = run_cli(&spec, "hello", false, &sender, &Stop::default(), &state);
            let mut output: Vec<_> = receiver.try_iter().collect();
            output.push(done);
            assert!(matches!(&output[..], [AgentEvent::Error { message, .. }, AgentEvent::TurnDone { .. }] if message.contains("local ACP")));
        }
    }

    #[test]
    fn acp_only_refusals_use_the_registered_adapters_sign_in_guidance() {
        struct AcpOnlyAgent(Option<&'static str>);
        impl AgentAdapter for AcpOnlyAgent {
            fn ids(&self) -> &'static [&'static str] {
                &["test-acp-agent"]
            }
            fn args(&self, _context: &ArgsCx) -> Vec<String> {
                Vec::new()
            }
            fn requires_acp(&self) -> bool {
                true
            }
            fn sign_in_fix(&self) -> Option<String> {
                self.0.map(str::to_string)
            }
        }
        for guidance in [None, Some("Use test-agent sign-in.")] {
            let config = BackendConfig {
                name: "Test agent".into(),
                kind: BackendKind::AgentCli,
                model: "test-acp-agent".into(),
                base_url: None,
                ssh_host: None,
                enabled: true,
            };
            let mut spec = CliSpec::new(config, BackendOptions::default(), false, None);
            spec.adapters.register(Arc::new(AcpOnlyAgent(guidance)));
            let (sender, receiver) = std::sync::mpsc::channel();
            let state = RunState { session: Arc::default(), verified: Arc::default(), lost: Arc::default(), failure: Arc::default(), empty: Arc::default() };
            let done = run_cli(&spec, "hello", false, &sender, &Stop::default(), &state);
            let mut output: Vec<_> = receiver.try_iter().collect();
            output.push(done);
            let [AgentEvent::Error { remediation: Some(fix), .. }, AgentEvent::TurnDone { .. }] = output.as_slice() else { panic!("{output:?}") };
            assert!(fix.contains("test-acp-agent") && fix.contains("remove the SSH host") && fix.contains("do not disable ACP"), "{fix}");
            assert!(!fix.to_lowercase().contains("copilot"), "{fix}");
            assert_eq!(fix.contains("Use test-agent sign-in."), guidance.is_some());
        }
    }

    /// A Clean room run of an agent whose reads can't be checked is refused on the path every
    /// native run takes, before its program starts.
    #[cfg(unix)]
    #[test]
    fn a_clean_room_run_of_aider_is_refused_before_it_starts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("aider");
        std::fs::write(&program, "#!/bin/sh\necho run >> \"$(dirname \"$0\")/runs\"\nexit 0\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = BackendConfig { name: "Aider".into(), kind: BackendKind::AgentCli, model: "aider".into(), base_url: None, ssh_host: None, enabled: true };
        let options = BackendOptions { command: Some(program.display().to_string()), ..Default::default() };
        let mut spec = CliSpec::new(config, options, false, None);
        spec.deep = false;
        let mut c = CliConversation::new(spec);
        c.send("x");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        while std::time::Instant::now() < deadline && !all.iter().any(|e| matches!(e, AgentEvent::TurnDone { .. })) {
            all.extend(c.poll());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(all.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("Clean room"))), "{all:?}");
        assert!(!dir.path().join("runs").exists(), "Aider must not start in a Clean room run");
    }
}
