//! How each agent CLI is driven: its arguments, the flags it must have, how its output stream
//! reads, and anything it needs before a run (a sign-in check). Each is an [`AgentAdapter`]; an
//! [`AgentAdapters`] registry maps agent ids to them, and an agent it doesn't know gets the plain
//! adapter (prompt in, text out). Add an agent by implementing the trait and registering it.

use super::*;

mod aider;
mod antigravity;
mod copilot;
mod devin;
mod dsh;
mod grok;
mod hermes;
mod kimi_code;
mod maki;
mod opencode;
mod zcode;
pub use aider::Aider;
pub use antigravity::Antigravity;
pub use copilot::Copilot;
pub use devin::Devin;
pub use dsh::DeepSeekHarness;
pub use grok::Grok;
pub use hermes::Hermes;
pub use kimi_code::KimiCode;
pub use maki::Maki;
pub use opencode::OpenCode;
pub use zcode::ZCode;

/// What a run's arguments are built from.
pub struct ArgsCx<'a> {
    pub options: &'a BackendOptions,
    /// The message, already protected from being read as a flag.
    pub prompt: &'a str,
    pub preamble: &'a str,
    pub mcp: &'a McpCommand,
    /// A saved session to continue (only passed to adapters that [`resume`](AgentAdapter::resumes)).
    pub resume: Option<&'a str>,
    /// Build mode: the agent may edit files; approvals and questions come to us.
    pub builder: bool,
    /// Clean room: reads go through our approval tool too, so the original stays out of reach.
    pub reads_checked: bool,
    /// A question about a build: only reading (none in Clean room), no tool server, and a fresh
    /// session or a fork that leaves the builder's session unchanged.
    pub question: bool,
    /// Where the message was written, for an adapter that [reads it from a file](AgentAdapter::reads_message_file);
    /// None over SSH, or when the file couldn't be written, and the message goes in argv.
    pub message_file: Option<&'a Path>,
    /// Where an adapter that [writes its own files for a run](AgentAdapter::run_files) puts them:
    /// a folder of that run's own, which the caller deletes when the run is over. `None`: this
    /// run keeps nothing, or the folder couldn't be made.
    pub run_dir: Option<&'a Path>,
}

/// One way of driving an agent CLI.
pub trait AgentAdapter: Send + Sync {
    /// The agent id this adapter is registered under (`gemini-cli`), plus any other names.
    fn ids(&self) -> &'static [&'static str];
    /// argv after the program for one message.
    fn args(&self, cx: &ArgsCx) -> Vec<String>;
    /// Whether this agent supplies its own live model and thinking choices.
    fn has_model_catalog(&self) -> bool {
        false
    }

    fn model_catalog_depends_on_selection(&self) -> bool {
        false
    }
    /// Query models visible in this backend's execution context, respecting cancellation.
    /// Agents without catalogue support return an empty list.
    fn model_catalog(
        &self,
        _config: &BackendConfig,
        _options: &BackendOptions,
        _directory: Option<&Path>,
        _stop: &Stop,
    ) -> Result<Vec<models::AgentModel>, ToolError> {
        Ok(Vec::new())
    }
    /// Check a saved choice in the actual run context before invoking the agent.
    fn validate_model(&self, _config: &BackendConfig, _options: &BackendOptions, _directory: Option<&Path>, _stop: &Stop) -> Result<(), ToolError> {
        Ok(())
    }
    /// Refuse options that the native transport cannot support, before preflight or process I/O.
    /// Saving a model choice and discovering its catalogue do not imply native execution support.
    /// `cwd` is the folder the agent will run in on this computer.
    fn check_native_options(&self, _options: &BackendOptions, _cwd: Option<&Path>) -> Result<(), ToolError> {
        Ok(())
    }

    /// Check native settings where an SSH agent actually runs.
    fn check_remote_options(&self, options: &BackendOptions, _host: &str, _stop: &Stop) -> Result<(), ToolError> {
        self.check_native_options(options, None)
    }

    /// An environment setting that must be applied on the SSH host.
    fn remote_run_env(&self) -> Option<(&'static str, String)> {
        None
    }

    /// Use ACP by default and refuse the per-message CLI runner. An explicit `acp = false` or
    /// an SSH host must fail rather than opening an interactive agent with no approval channel.
    fn requires_acp(&self) -> bool {
        false
    }
    /// Startup arguments before the ACP flags: models, effort and the tools this access mode
    /// may expose. The default keeps the backend's extra arguments unchanged.
    fn acp_options(&self, options: &BackendOptions, _access: Access) -> Vec<String> {
        options.args.clone()
    }
    /// Session-only MCP startup flags for an agent that needs more than `session/new`'s server
    /// list. Questions never receive these flags, and the person's saved config isn't changed.
    fn acp_mcp_options(&self, _mcp: &McpCommand) -> Vec<String> {
        Vec::new()
    }
    /// Include `"type": "stdio"` on the MCP server in `session/new`. Grok's server enum requires
    /// it. Other agents leave it off, so a session that has not been checked with the field
    /// stays on the payload it already accepts.
    fn acp_mcp_stdio_type(&self) -> bool {
        false
    }
    /// Arguments after the ACP mode words and the model flag, still before a trailing subcommand.
    /// The default adds none, so agents whose flags already sit in [`acp_options`](Self::acp_options)
    /// stay unchanged.
    fn acp_mode_options(&self, _options: &BackendOptions, _access: Access) -> Vec<String> {
        Vec::new()
    }
    /// Words after every other ACP argument. Grok Build needs `stdio` last.
    fn acp_trailing(&self) -> &'static [&'static str] {
        &[]
    }
    /// This agent can make pictures, 3D models and other assets itself (its own image and 3D
    /// generation), so a project that lets the connected AI make assets first sends it to do so.
    /// The default is no: it falls back to the asset service or simple shapes.
    fn makes_assets(&self) -> bool {
        false
    }
    /// Session options applied with `session/set_config_option` after the session opens, in order,
    /// before the conversation is ready. Each value is sent as a JSON string. The default sets none.
    fn acp_session_config(&self, _options: &BackendOptions) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Refuse backend options that could bypass this adapter's restrictions, before its ACP
    /// process starts. The refusal is kept on the conversation and reported by `send`.
    fn validate_options(&self, _options: &BackendOptions) -> Result<(), ToolError> {
        Ok(())
    }
    /// Refuse an access mode this agent cannot hold. The default allows every mode. A refusal
    /// is kept beside [`validate_options`](Self::validate_options) and reported by `send`.
    /// Model-list discovery sends no prompt, so it does not apply this check.
    fn validate_access(&self, _access: Access) -> Result<(), ToolError> {
        Ok(())
    }
    /// The model shown in Settings: an explicit choice or the CLI's own default. `None` means
    /// the agent picks its model and doesn't offer a model selector here.
    fn model_in_use(&self, _options: Option<&BackendOptions>) -> Option<String> {
        None
    }
    /// Models the person can choose, from a catalogue or a bounded agent query. May block:
    /// call off the UI thread. Empty means this agent offers no choices.
    fn model_choices(&self, _config: &BackendConfig, _options: &BackendOptions) -> Result<Vec<String>, ToolError> {
        Ok(Vec::new())
    }
    /// Whether its choices start with `default`: no model is passed, so the agent uses the one
    /// its own settings name.
    fn offers_own_default(&self) -> bool {
        false
    }
    /// Whether this adapter offers context and reasoning controls beyond the model selector.
    fn supports_model_tuning(&self) -> bool {
        false
    }
    /// `(help invocation, substrings it must mention)`, checked once before the first run; when
    /// they're missing the run falls back to the plain adapter. Empty: nothing to check.
    fn required_flags(&self) -> (&'static [&'static str], &'static [&'static str]) {
        (&[], &[])
    }
    /// `program <prompt>` answers and exits, so the plain adapter is a fallback. When it opens an
    /// interactive session instead, a failed flag check keeps this adapter, and the run says what
    /// went wrong (#199).
    fn plain_fallback(&self) -> bool {
        true
    }
    /// When the flag check fails and there's no plain fallback: the error and its fix, if this
    /// agent can't work without those flags (else the run tries anyway).
    fn missing_flags_error(&self) -> Option<(&'static str, &'static str)> {
        None
    }
    /// The CLI writes one JSON event per line (else its output is the answer text).
    fn streams_json(&self) -> bool {
        true
    }
    /// Events for one parsed JSON line.
    fn parse(&self, _p: &mut StreamParser, _v: &Value) -> Vec<AgentEvent> {
        Vec::new()
    }
    /// Diagnostics that an agent reports outside its JSON stream.
    fn parse_stderr(&self, _p: &mut StreamParser, _line: &str) -> Vec<AgentEvent> {
        Vec::new()
    }
    /// It can continue a saved session.
    fn resumes(&self) -> bool {
        false
    }
    /// It honours [`ArgsCx::question`]: it can be held to reading only, using a fresh session
    /// or leaving a resumed session unchanged. Questions go only to adapters that say so.
    fn answers_questions(&self) -> bool {
        false
    }
    /// The message goes in on stdin, not in argv: a long one passes Windows' command-line limit
    /// ("The filename or extension is too long", os error 206, #402).
    fn prompt_on_stdin(&self) -> bool {
        false
    }
    /// The message (preamble first) goes in a file on this computer, named in
    /// [`ArgsCx::message_file`], for an agent that reads one but not stdin: a long one passes
    /// Windows' command-line limit too (#402).
    fn reads_message_file(&self) -> bool {
        false
    }
    /// Whether a run of this adapter writes files of its own that must not outlive it: a tool
    /// server given as a config file, or an overlay carrying the chosen model. When true, the
    /// runner makes a private folder for the run and deletes it when the run is over — a stopped
    /// run included — and hands its path over as [`ArgsCx::run_dir`]. `false`: nothing is written.
    fn run_files(&self) -> bool {
        false
    }
    /// What goes in on stdin when [`prompt_on_stdin`](AgentAdapter::prompt_on_stdin) says so:
    /// the message, with the preamble in front for an agent that takes no separate one.
    fn stdin_text(&self, _preamble: &str, prompt: &str) -> String {
        prompt.to_string()
    }
    /// The process for a local run of `program` (an adapter may clean its environment). Its help
    /// probe and connection test start the program this way too.
    fn process(&self, program: &str) -> Process {
        Process::new(program)
    }
    /// The arguments a connection test runs the program with, printing its first line.
    fn version_args(&self) -> &'static [&'static str] {
        &["--version"]
    }
    /// Refuse a run whose arguments (after `program`) the command line can't hold, for an agent
    /// that only takes its message in argv, before anything starts (#402).
    fn check_argv(&self, _program: &str, _args: &[String]) -> Result<(), ToolError> {
        Ok(())
    }
    /// Whether it still names an account it was signed in to, so a sign-in that doesn't work any
    /// more has expired (or was signed out) rather than never happened.
    fn signed_in_before(&self) -> bool {
        false
    }
    /// Whether it's signed in, checked before a local build or connection test. `None`: can't
    /// tell; leave version-only results unchanged and let the run report any sign-in problem.
    fn signed_in(&self, _program: &str) -> Option<bool> {
        None
    }
    /// What its sign-in check says: signed in or not, and, for an agent whose status says so,
    /// whether it uses a plan or a key and which account (#170). The default knows only
    /// [`signed_in`](AgentAdapter::signed_in).
    fn sign_in(&self, program: &str) -> Option<crate::billing::SignIn> {
        self.signed_in(program).map(crate::billing::SignIn::bare)
    }
    /// What its sign-in check says on an SSH host, when this adapter can ask the agent there
    /// (R5.3). `None`: it can't ask, or the answer was unreadable, so what the run is billed to
    /// stays unknown; the build goes on as before.
    fn remote_sign_in(&self, _host: &str, _program: &str, _options: &BackendOptions, _stop: Option<&CancelToken>) -> Option<crate::billing::SignIn> {
        None
    }
    /// Whether [`remote_sign_in`](AgentAdapter::remote_sign_in) can ask this agent on another
    /// computer. The project page says which builds a spending limit holds from this.
    fn remote_billing_check(&self) -> bool {
        false
    }
    /// Whether a remote sign-in check that finds the agent signed out stops the build before it
    /// starts, as the local check does. An agent that may be using another provider's key
    /// leaves that to the run, since its status check can't see that provider.
    fn remote_signed_out_blocks(&self) -> bool {
        false
    }
    /// The plain-words fix for a remote sign-in that failed, when this adapter can name one.
    /// `options` are the backend's saved options, so the fix can use the same folder the run will.
    fn remote_sign_in_fix(&self, _host: &str, _program: &str, _options: &BackendOptions) -> Option<String> {
        None
    }
    /// The plain-words fix when sign-in preflight or ACP startup fails. Login stays in the CLI.
    fn sign_in_fix(&self) -> Option<String> {
        None
    }
    /// The arguments that stop one run once it has spent `usd` (R5.3), for an agent that takes such
    /// a cap. `None`: it takes none, and is only checked between turns.
    fn budget_args(&self, _usd: f64) -> Option<Vec<String>> {
        None
    }
    /// Whether what a build needs from this computer is there, for an agent that's handed our tool
    /// server, checked before a build starts. An agent that isn't handed it has nothing to check.
    /// `stop` ends the check when the person stops the build.
    fn check_tool_server(&self, _stop: &CancelToken) -> Result<(), ToolError> {
        Ok(())
    }
    /// An environment variable that hands a local native run our tool server, for an agent that
    /// takes it from its environment rather than its arguments.
    fn mcp_env(&self, _mcp: &McpCommand, _access: Access) -> Result<Option<(&'static str, String)>, ToolError> {
        Ok(None)
    }
    /// Whether what a build needs on a remote SSH host is there, checked before a build starts.
    /// Default: nothing to check on the host. `stop` ends the check when the person stops the build.
    fn check_remote_tool_server(&self, _host: &str, _stop: &CancelToken) -> Result<(), ToolError> {
        Ok(())
    }
    /// Prepare this run's tool server on a remote SSH host (a config file there), returning the
    /// environment variable to set on the remote command. Default: the agent can't carry one.
    fn remote_tool_server(&self, _host: &str, _mcp: &McpCommand, _access: Access) -> Result<Option<(&'static str, String)>, ToolError> {
        Ok(None)
    }
    /// The file in which this computer keeps the agent's saved session `id`, so the project can
    /// keep a copy that travels with it. `None`: it keeps none we can copy, or not here.
    fn session_file(&self, _id: &str) -> Option<std::path::PathBuf> {
        None
    }
    /// What a new session needs to know of an earlier one, read from a kept copy of its
    /// [`session_file`](AgentAdapter::session_file): what it was asked and what it said, the
    /// newest kept, within `max` characters. `None`: nothing to tell.
    fn handoff(&self, _saved: &str, _max: usize) -> Option<String> {
        None
    }
    /// Put a kept copy of session `id` back where the agent looks for it, for a run in `cwd`,
    /// when this computer doesn't have it, so the same session carries on. `Ok(true)`: put
    /// back; `Ok(false)`: nothing to do (it's here already, or this agent keeps none).
    fn restore_session(&self, _id: &str, _saved: &[u8], _cwd: &std::path::Path) -> Result<bool, ToolError> {
        Ok(false)
    }
    /// The environment variable that moves the agent's own folder (its sign-in, settings and
    /// sessions), for [`BackendOptions::config_dir`]. `None`: it has none, and the setting is
    /// ignored.
    fn folder_var(&self) -> Option<&'static str> {
        None
    }
    /// This adapter for the agent kept in `folder` on this computer: it runs there, checks the
    /// sign-in there and keeps its sessions there. `None` when it has no such folder.
    fn in_folder(&self, _folder: std::path::PathBuf) -> Option<Arc<dyn AgentAdapter>> {
        None
    }
    /// Remove session `id` that a turn run with `program` left unfinished (stopped, failed or timed
    /// out), so nothing the agent keeps running in the background picks it up again and goes on
    /// working after we stopped it (#1115). `host`: the SSH host it ran on, None for this computer.
    /// Default: this agent leaves nothing that resumes by itself.
    fn discard_unfinished(&self, _program: &str, _id: &str, _host: Option<&str>) -> Result<(), ToolError> {
        Ok(())
    }
    /// Whether [`discard_unfinished`](Self::discard_unfinished) really deletes sessions. Only then
    /// is a turn's session recorded for a later sweep, and only then does a sweep take a record's
    /// session as deleted (the default's `Ok` deletes nothing).
    fn discards_sessions(&self) -> bool {
        false
    }
}

/// The adapters a run can use.
#[derive(Clone)]
pub struct AgentAdapters {
    adapters: Vec<Arc<dyn AgentAdapter>>,
}

impl std::fmt::Debug for AgentAdapters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.adapters.iter().map(|a| a.ids().first().copied().unwrap_or_default())).finish()
    }
}

impl Default for AgentAdapters {
    fn default() -> Self {
        AgentAdapters::built_in()
    }
}

impl AgentAdapters {
    /// The built-in coding agents, including the ACP-only Copilot, Grok Build and Kimi Code
    /// adapters and Devin's.
    pub fn built_in() -> AgentAdapters {
        AgentAdapters {
            adapters: vec![
                Arc::new(GeminiCli),
                Arc::new(OpenCode),
                Arc::new(Antigravity),
                Arc::new(Hermes),
                Arc::new(Maki),
                Arc::new(Aider),
                Arc::new(Copilot),
                Arc::new(Grok),
                Arc::new(DeepSeekHarness),
                Arc::new(Devin),
                Arc::new(KimiCode),
                Arc::new(ZCode::new()),
            ],
        }
    }

    /// Add an adapter; it takes over any ids it shares with one already registered.
    pub fn register(&mut self, adapter: Arc<dyn AgentAdapter>) {
        self.adapters.retain(|a| !a.ids().iter().any(|id| adapter.ids().contains(id)));
        self.adapters.push(adapter);
    }

    /// Every registered adapter, in the order they were registered.
    pub fn all(&self) -> &[Arc<dyn AgentAdapter>] {
        &self.adapters
    }

    /// The adapter for an agent id; one it doesn't know gets the plain adapter.
    pub fn for_agent(&self, agent: &str) -> Arc<dyn AgentAdapter> {
        self.adapters.iter().find(|a| a.ids().contains(&agent)).cloned().unwrap_or_else(|| Arc::new(Plain))
    }

    /// The adapter for an agent with a backend's options: in the folder they choose for it, when
    /// it keeps one ([`AgentAdapter::in_folder`]).
    pub fn for_backend(&self, agent: &str, options: &BackendOptions) -> Arc<dyn AgentAdapter> {
        let adapter = self.for_agent(agent);
        options.config_dir_here().and_then(|dir| adapter.in_folder(dir)).unwrap_or(adapter)
    }
}

/// Any CLI: the prompt as its last argument, its output streamed as text.
pub struct Plain;

impl AgentAdapter for Plain {
    fn ids(&self) -> &'static [&'static str] {
        &[]
    }
    fn args(&self, cx: &ArgsCx) -> Vec<String> {
        let mut a = cx.options.args.clone();
        a.push(format!("{}{}", cx.preamble, cx.prompt));
        a
    }
    fn streams_json(&self) -> bool {
        false
    }
}

/// Gemini CLI (`--output-format stream-json`). Flags are checked against `gemini --help`.
pub struct GeminiCli;

impl AgentAdapter for GeminiCli {
    fn ids(&self) -> &'static [&'static str] {
        &["gemini-cli", "gemini"]
    }

    /// Gemini CLI reads its message from stdin and appends `-p` to it, so a long one can't pass
    /// Windows' command-line limit, which is 8,191 characters through npm's `gemini.cmd`.
    fn prompt_on_stdin(&self) -> bool {
        true
    }

    fn stdin_text(&self, preamble: &str, prompt: &str) -> String {
        format!("{preamble}{prompt}")
    }

    fn args(&self, cx: &ArgsCx) -> Vec<String> {
        let mut a = cx.options.args.clone();
        if let Some(m) = &cx.options.cli_model {
            a.extend(["-m".into(), m.clone()]);
        }
        // An empty `-p` keeps it headless and adds nothing to the message on stdin (see `stdin_text`).
        a.extend(["--output-format".into(), "stream-json".into(), "-p".into(), String::new()]);
        a
    }

    fn required_flags(&self) -> (&'static [&'static str], &'static [&'static str]) {
        (&["--help"], &["--output-format", "stream-json"])
    }

    fn parse(&self, p: &mut StreamParser, v: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        match s("type").as_str() {
            "init" => p.session_id = v.get("session_id").and_then(Value::as_str).map(str::to_string),
            "message" if s("role") == "assistant" => out.push(AgentEvent::TextDelta { text: s("content") }),
            "tool_use" => {
                let id = s("tool_id");
                let name = s("tool_name");
                out.push(p.started(&id, &name, v.get("parameters").cloned().unwrap_or(Value::Null)));
            }
            "tool_result" => {
                let id = s("tool_id");
                let ok = s("status") != "error";
                let text = v.get("output").map(content_text).unwrap_or_default();
                out.push(p.finished(&id, ok, &text));
            }
            "error" => out.push(AgentEvent::Error { message: format!("Gemini CLI: {}", s("message")), remediation: None, log: None }),
            "result" => {
                p.saw_result = true;
                if let Some(st) = v.get("stats") {
                    p.usage_reported = true;
                    p.input_tokens = st.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    p.output_tokens = st.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                }
                // Documented stream-json only ever ends a run with `result` on success (a failure
                // is its own `error` event instead), but a `status` other than "success" here, if
                // one is ever sent, must still fail the turn rather than quietly counting as done:
                // `saw_result` alone now also decides whether a lingering process is treated as
                // finished (`RESULT_GRACE` in `run_cli`).
                if let Some(status) = v.get("status").and_then(Value::as_str).filter(|s| *s != "success") {
                    let why = v.get("error").and_then(Value::as_str).unwrap_or(status);
                    out.push(AgentEvent::Error { message: format!("Gemini CLI: {why}"), remediation: None, log: None });
                }
            }
            _ => {}
        }
        out
    }
}

/// The environment a remote sign-in check needs: the folder the agent keeps its sign-in in, when
/// it has one, so the check reads the same account the build will use.
pub(super) fn remote_folder_env(folder_var: Option<&'static str>, options: &BackendOptions) -> Vec<(&'static str, String)> {
    folder_var.zip(options.config_dir_text()).map(|(var, dir)| (var, dir.to_string())).into_iter().collect()
}

/// One `ssh` run for a remote set-up step. Never interactive (`BatchMode`, stdin closed).
fn ssh_run(host: &str, line: &str, timeout: std::time::Duration, stop: Option<&CancelToken>) -> Result<craft_anything_platform::Output, ToolError> {
    let argv = crate::ssh::ssh_line_args(host, line.to_string());
    let mut proc = craft_anything_platform::process::Process::new("ssh").args(&argv).timeout(timeout).stdout_cap(64 * 1024);
    if let Some(stop) = stop {
        let stop = stop.clone();
        proc = proc.cancel_when(move || stop.is_cancelled());
    }
    proc.run()
}

/// `command -v` only promises a nonzero status for a missing program: 127 is the shell's own "not
/// found", which [`crate::ssh::diagnose`] turns into how to install it or put it on the PATH.
/// It prints where the helper is, which [`remote_cli_path`] reads.
pub(super) const REMOTE_CHECK_LINE: &str = "command -v takumi-anything-cli || exit 127";

/// Where `takumi-anything-cli` is on `host`, as an absolute path: an agent starts the tool
/// server with its own PATH, which may differ from the one ssh gave the check. None: the host
/// didn't say, so the bare name stays.
pub(super) fn remote_cli_path(host: &str) -> Option<String> {
    let out = ssh_run(host, REMOTE_CHECK_LINE, std::time::Duration::from_secs(15), None).ok().filter(|out| out.success)?;
    absolute_path_line(&out.stdout_text())
}

/// The first line of `text` when it is an absolute path; a shell function, alias or banner isn't.
fn absolute_path_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    line.starts_with('/').then(|| line.to_string())
}

#[cfg(test)]
mod remote_path_tests {
    use super::absolute_path_line;

    #[test]
    fn only_an_absolute_path_is_taken_as_the_helper_location() {
        assert_eq!(absolute_path_line("/home/a/.cargo/bin/takumi-anything-cli\n").as_deref(), Some("/home/a/.cargo/bin/takumi-anything-cli"));
        assert_eq!(absolute_path_line("\n  /opt/ca/takumi-anything-cli  \n").as_deref(), Some("/opt/ca/takumi-anything-cli"));
        assert_eq!(absolute_path_line("takumi-anything-cli"), None);
        assert_eq!(absolute_path_line("alias takumi-anything-cli='x'"), None);
        assert_eq!(absolute_path_line(""), None);
    }
}

/// The remote helper is on PATH, checked before a build starts (the remote server runs it). For
/// every agent that's handed our tool server over SSH, as the local check is for one here.
fn remote_check(host: &str, stop: Option<&CancelToken>) -> Result<(), ToolError> {
    let out = ssh_run(host, REMOTE_CHECK_LINE, std::time::Duration::from_secs(15), stop)?;
    if out.success {
        return Ok(());
    }
    Err(remote_failure(host, &out))
}

/// Map the remote failure onto the fix, reusing the ssh failure wording other remote runs use.
pub(super) fn remote_failure(host: &str, out: &craft_anything_platform::Output) -> ToolError {
    if let Some(failure) = crate::ssh::diagnose(host, "takumi-anything-cli", crate::ssh::is_git_server(host), out.code, out.stderr_end_text().as_str()) {
        return ToolError::new(ErrorCode::EngineMissing, format!("Takumi Anything can't set up its tools on {host}: {}.", failure.what))
            .with_remediation(failure.fix);
    }
    let end = out.end_text();
    let trimmed = end.trim();
    let n = trimmed.chars().count();
    let snippet: String = trimmed.chars().skip(n.saturating_sub(200)).collect();
    let exit = out.code.map_or_else(|| "it was stopped".to_string(), |code| format!("exit {code}"));
    ToolError::new(ErrorCode::EngineMissing, format!("Takumi Anything couldn't set up its tools on {host}: ssh didn't come back as expected ({exit})."))
        .with_remediation(if snippet.is_empty() {
            "Check that takumi-anything-cli is on the PATH this ssh session uses, and that the host lets you run programs over ssh.".to_string()
        } else {
            format!("ssh said: {snippet}")
        })
}

#[cfg(test)]
mod tests {
    use super::{BackendOptions, remote_folder_env};

    #[test]
    fn remote_folder_env_carries_only_a_set_folder() {
        let options = BackendOptions { config_dir: Some("~/accounts/work".into()), ..Default::default() };
        assert_eq!(remote_folder_env(Some("AGENT_DIR"), &options), [("AGENT_DIR", "~/accounts/work".to_string())]);
        assert!(remote_folder_env(Some("AGENT_DIR"), &BackendOptions::default()).is_empty());
        assert!(remote_folder_env(None, &options).is_empty());
    }
}
