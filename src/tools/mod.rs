//! Tool registry. Every tool is enabled unless a filter says otherwise — thegan
//! has no permission layer, but `THEGAN_TOOLS`/`--tools` and
//! `THEGAN_NO_TOOLS`/`--no-tools` narrow the advertised set (a headless review
//! run wants `read`, `grep`, `list` and `bash`, not `write`).
//!
//! A root ([`ToolRegistry::with_root`]) confines the read-only tools to a tree,
//! and a file list ([`ToolRegistry::with_files`]) confines them further to
//! exactly the named files — the strict mode a review runs in when it was
//! handed a file list and must not look past it.
//!
//! One exception is not a filter either, it is a capability: `send_file` exists
//! only where a chat does. The serving channel installs a
//! [`crate::config::Sender`] at startup, and without one the tool is left out
//! of the advertised list instead of failing when the model calls it.

mod bash;
mod edit;
mod grep;
mod list;
#[cfg(feature = "mcp")]
pub(crate) mod mcp;
mod read;
mod send_file;
pub(crate) mod spawn;
pub(crate) mod web;
mod write;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

/// Model-facing output caps. Without these a single log dump or `tail -c`
/// blows the context window and forces repeated compactions, which lose the
/// very details the answer needs. Mirrors Pi's limits.
const MAX_OUTPUT_LINES: usize = 2000;
const MAX_OUTPUT_BYTES: usize = 50 * 1024;

/// Hard cap on a file the read/edit tools load whole into memory. grep has
/// its own 2 MB cap; without one here, reading a huge log/PDF/DB allocates it
/// all before the output cap applies — an OOM kill on a small host.
pub(crate) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Guard for tools that read a whole file: regular files only (a FIFO would
/// block the open forever inside `block_in_place`, losing a runtime worker),
/// and bounded size. Symlinks are followed by `metadata`, so a link to a
/// regular file is fine while a link to a FIFO/device is rejected.
pub(crate) fn check_regular_file(path: &str) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file (use bash for special files)".into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "file is {} bytes (limit {}); use bash head/tail/grep instead",
            meta.len(),
            MAX_FILE_BYTES
        ));
    }
    Ok(())
}

/// Replace a file's content without ever leaving it half written: the new
/// content goes to a temporary file next to the target, which is then renamed
/// over it. A write that fails (disk full, quota) leaves the original intact.
///
/// A symlink is followed, so the link stays a link and its target changes; an
/// existing file keeps its permissions.
pub(crate) fn write_file_atomically(path: &str, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let given = std::path::Path::new(path);
    let target = match std::fs::canonicalize(given) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => given.to_path_buf(),
        Err(e) => return Err(e),
    };
    let name = target
        .file_name()
        .ok_or_else(|| std::io::Error::other("not a file path"))?
        .to_string_lossy()
        .into_owned();
    let tmp = target.with_file_name(format!(".{name}.thegan-{}.tmp", std::process::id()));
    let permissions = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let result = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if let Some(permissions) = permissions {
            std::fs::set_permissions(&tmp, permissions)?;
        }
        std::fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Built-in tool names, for validating a filter before a run starts. A typo in
/// `--tools` would otherwise silently hide every tool. A host that adds tools
/// through [`ToolRegistry::with_tool`] validates against its own set instead.
pub const BUILTIN_NAMES: &[&str] = &[
    "bash",
    "spawn",
    "read",
    "write",
    "edit",
    "grep",
    "list",
    "web_search",
    "web_fetch",
    "send_file",
    "memory",
];

/// Filter entries that name no tool we know: neither a built-in, nor a
/// wildcard, nor an MCP name (`mcp__<server>__<tool>`). Returned in the order
/// they were given so the error message reads like the argument.
pub fn unknown_tool_names(allow: &[String], deny: &[String]) -> Vec<String> {
    allow
        .iter()
        .chain(deny)
        .filter(|name| {
            let n = name.as_str();
            !(BUILTIN_NAMES.contains(&n) || n.starts_with("mcp__") || is_wildcard(n))
        })
        .cloned()
        .collect()
}

/// The only wildcard `filter_matches` implements: `*` alone, or one trailing
/// `*`. Anything else that looks like a pattern (`bas?`, `b*sh`) would pass
/// validation and then match nothing, so it is rejected as unknown instead.
fn is_wildcard(entry: &str) -> bool {
    entry
        .strip_suffix('*')
        .is_some_and(|prefix| !prefix.contains(['*', '?']))
}

/// A filter entry against a tool name. `*` matches everything, a trailing `*`
/// matches a prefix (so `mcp__*` reaches every MCP tool of every server), and
/// anything else must match exactly.
fn filter_matches(pattern: &str, name: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

pub struct ToolRegistry {
    /// `<memory dir>/jobs`; passed to the spawn tool so it follows the loaded
    /// configuration instead of re-reading `THEGAN_MEMORY_DIR`.
    jobs_root: std::path::PathBuf,
    /// Tool names to offer (`THEGAN_TOOLS`/`--tools`). Empty means every tool.
    allow: Vec<String>,
    /// Tool names to leave out (`THEGAN_NO_TOOLS`/`--no-tools`). Wins over
    /// `allow`.
    deny: Vec<String>,
    /// External MCP servers (`THEGAN_MCP_SERVERS`), connected once at startup.
    /// `None` when nothing is configured, which is the default and keeps the
    /// whole MCP path — and its subprocesses — out of the way. Absent entirely
    /// without the `mcp` feature.
    #[cfg(feature = "mcp")]
    mcp: Option<Arc<mcp::Pool>>,
    /// A root the read-only tools resolve relative paths against. `None` — the
    /// default — means the process's working directory, which is what a CLI
    /// wants; a host that reviews a tree somewhere else sets it.
    root: Option<std::path::PathBuf>,
    /// The exact files a strict run may look at. `None` — the default — means
    /// the whole root; `Some` confines `read`, `grep` and `list` to these
    /// paths: a `read` of anything else is refused, `grep` searches only them,
    /// and `list` shows only them. A host that hands the model a file list and
    /// wants it held to that list sets this.
    files: Option<Vec<std::path::PathBuf>>,
    /// How to reach the chat, installed by the serving channel. `None` in the
    /// local CLI: there is no chat, so `send_file` is not offered at all
    /// instead of failing at call time.
    sender: Option<Arc<dyn crate::config::Sender>>,
    /// Tools the host added ([`ToolRegistry::with_tool`]). Offered after the
    /// built-ins and dispatched before them, so a library can name a tool the
    /// binary does not know — errwise's `submit_findings`, say.
    custom: Vec<CustomTool>,
}

/// One tool a host adds on top of the built-ins.
///
/// The handler runs on the tool thread, like a built-in: it must not touch the
/// tokio runtime, and it takes the parsed arguments and returns the text the
/// model sees. Its result is passed through as-is — the host owns that size —
/// unlike a built-in, whose output the registry caps.
pub struct CustomTool {
    pub name: String,
    pub spec: Value,
    pub handler: Box<dyn Fn(&Value) -> String + Send + Sync>,
}

impl ToolRegistry {
    pub fn new(jobs_root: std::path::PathBuf) -> Self {
        // MCP servers are subprocesses; without the feature the registry does
        // not even read `THEGAN_MCP_SERVERS`.
        #[cfg(feature = "mcp")]
        let mcp = {
            let pool = mcp::Pool::from_env().map(Arc::new);
            if let Some(pool) = &pool {
                pool.report();
                mcp::Pool::spawn_retries(pool);
            }
            pool
        };
        ToolRegistry {
            jobs_root,
            allow: Vec::new(),
            deny: Vec::new(),
            #[cfg(feature = "mcp")]
            mcp,
            root: None,
            files: None,
            sender: None,
            custom: Vec::new(),
        }
    }

    /// Narrow the tools the model is offered and allowed to call. The registry
    /// is the only place the filter is applied, so the advertised schemas and
    /// the dispatch cannot drift apart.
    pub fn with_filter(mut self, allow: Vec<String>, deny: Vec<String>) -> Self {
        self.allow = allow;
        self.deny = deny;
        self
    }

    /// Whether `name` survives the filter. Unknown names are refused rather
    /// than passed to a tool, so a typo cannot look like a model failure.
    pub fn enabled(&self, name: &str) -> bool {
        let allowed = self.allow.is_empty() || self.allow.iter().any(|p| filter_matches(p, name));
        let denied = self.deny.iter().any(|p| filter_matches(p, name));
        allowed && !denied
    }

    /// The names this registry advertises, in order.
    pub fn names(&self) -> Vec<String> {
        spec_names(&self.specs())
    }

    /// Every name the process *could* offer, ignoring the filter. Used to tell
    /// a filter that narrows things from one that leaves nothing behind.
    pub fn all_names(&self) -> Vec<String> {
        let mut specs = self.core_specs();
        if self.sender.is_some() {
            specs.push(send_file::spec());
        }
        #[cfg(feature = "mcp")]
        if let Some(pool) = &self.mcp {
            specs.extend(pool.specs());
        }
        spec_names(&specs)
    }

    /// A filter that leaves nothing to call is always a mistake — the run would
    /// start with no tool at all, and an empty value already means "no filter".
    /// This is what catches a wildcard that matches nothing, `--tools 'mcp__*'`
    /// on a host without MCP servers say; without it the typo looks exactly
    /// like a model that refuses to work.
    ///
    /// `extra` names tools the caller adds on top of the registry, in practice
    /// `memory`, which the agent offers itself.
    pub fn filter_problem(&self, extra: Option<&str>) -> Option<String> {
        if self.allow.is_empty() && self.deny.is_empty() {
            return None;
        }
        if !self.names().is_empty() {
            return None;
        }
        // Nothing advertised. A tool the caller adds itself still counts, so
        // ask about that one before calling the filter a mistake.
        if extra.is_some_and(|name| self.enabled(name)) {
            return None;
        }
        let mut available = self.all_names();
        if let Some(name) = extra {
            available.push(name.to_string());
        }
        Some(format!(
            "the tool filter leaves no tool enabled\n  allowed:   {}\n  denied:    {}\n  available: {}",
            listed(&self.allow, "(all)"),
            listed(&self.deny, "(none)"),
            available.join(", ")
        ))
    }

    /// Install the channel that `send_file` uploads through. Called by the
    /// Telegram service before the agent is built; the CLI never calls it and
    /// therefore never sees the tool.
    pub fn with_sender(mut self, sender: Arc<dyn crate::config::Sender>) -> Self {
        self.sender = Some(sender);
        self
    }

    /// Confine the read-only tools to this directory. `read` and `grep` resolve
    /// their `path` here, and a path that points outside it — absolute, climbing
    /// with `..`, or via a symlink — is refused.
    ///
    /// A host that works on a tree other than the process's working directory —
    /// a checkout in a temporary directory, say — points `read` and `grep` at it
    /// here. With [`with_filter`](Self::with_filter) this is the read-only mode:
    /// the tools a model may call are `read` and `grep`, and the only files they
    /// can reach are those under this root.
    pub fn with_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Confine the read-only tools to exactly these files. A path that is not
    /// one of them is refused, `grep` searches only them, and `list` shows only
    /// them — nothing else under the root can be reached. Paths may be relative
    /// to the root ([`with_root`](Self::with_root)) or absolute; a relative one
    /// is resolved against the root the same way a `path` argument is.
    ///
    /// This is the strict mode: the run is handed a file list, and the tools
    /// are held to it instead of to the whole tree. With a root and a filter
    /// that offers only the read-only tools, the model sees the files it was
    /// given and nothing more.
    pub fn with_files<I, P>(mut self, files: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: Into<std::path::PathBuf>,
    {
        self.files = Some(files.into_iter().map(Into::into).collect());
        self
    }

    /// A registry that can only read: `read`, `grep` and `list`, all confined
    /// to `root`, and nothing else offered. No path can leave the root — not by
    /// being absolute, not with `..`, not through a symlink — so a run that has
    /// a root cannot wander into a sibling checkout or the user's home. Inside
    /// the root nothing is held back: the root's own `.git`, `target/` and
    /// other ignored or generated files can be read and listed, and `grep`
    /// searches them when given their path (or, outside a git repository,
    /// even without one). To keep a run to the files under review, add
    /// [`with_files`](Self::with_files). This is the mode a review runs in.
    pub fn read_only(root: impl Into<std::path::PathBuf>) -> Self {
        Self::default()
            .with_filter(
                vec!["read".into(), "grep".into(), "list".into()],
                Vec::new(),
            )
            .with_root(root)
    }

    /// Add a tool the binary does not ship. The name is offered to the model
    /// with `spec` (a `{"type":"function","function":{…}}` object) and
    /// dispatched to `handler`, which runs on the tool thread like a built-in
    /// and must not touch the tokio runtime. Insertion order is kept, so a host
    /// can rely on the position of its own tools in the advertised list.
    pub fn with_tool(
        mut self,
        name: impl Into<String>,
        spec: Value,
        handler: impl Fn(&Value) -> String + Send + Sync + 'static,
    ) -> Self {
        self.custom.push(CustomTool {
            name: name.into(),
            spec,
            handler: Box::new(handler),
        });
        self
    }

    /// JSON schemas advertised to the model, after the filter.
    pub fn specs(&self) -> Vec<Value> {
        #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
        let mut specs = self.builtin_specs();
        #[cfg(feature = "mcp")]
        if let Some(pool) = &self.mcp {
            specs.extend(pool.specs().into_iter().filter(|s| spec_enabled(self, s)));
        }
        specs
    }

    fn builtin_specs(&self) -> Vec<Value> {
        let mut specs = self.core_specs();
        // Only a channel that can actually post to a chat is offered the tool:
        // the CLI has none and would otherwise advertise an upload that can
        // only fail at call time.
        if self.sender.is_some() {
            specs.push(send_file::spec());
        }
        specs.retain(|s| spec_enabled(self, s));
        specs
    }

    fn core_specs(&self) -> Vec<Value> {
        let mut specs = vec![
            json!({
                "type": "function",
                "function": {
                    "name": "bash",
                    "description": "Run a shell command and return combined stdout and stderr.",
                    "parameters": {
                        "type": "object",
                        "properties": { "command": { "type": "string" } },
                        "required": ["command"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "spawn",
                    "description": "Unix only. Manage detached background jobs that survive the bash timeout and turn limits. action=start runs 'command' via sh in a new session, logging to <memory dir>/jobs/<name>/log, and returns immediately; the exit code lands in that dir's 'exit' file. action=list shows all jobs with status and log tail. action=stop kills a running job by name. Use this for anything expected to run longer than the bash timeout (builds, benchmarks, downloads); poll with action=list in later turns. You do not have to poll for the finish: when a job stops running, the service posts a notice into this chat on its own. On macOS a running job is recognized, but leftover processes in a finished job's session cannot be detected.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "enum": ["start", "list", "stop"] },
                            "name": { "type": "string", "description": "short job id (letters, digits, -, _); required for start and stop" },
                            "command": { "type": "string", "description": "shell command to run; required for start" }
                        },
                        "required": ["action"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "read",
                    "description": "Read a text file. Output is capped (~2000 lines / 50 KB); for longer files page with `offset` (1-based start line) and `limit` (max lines).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "offset": { "type": "integer" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["path"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "write",
                    "description": "Write text to a file, creating or overwriting it.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "content": { "type": "string" }
                        },
                        "required": ["path", "content"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "edit",
                    "description": "Replace the single occurrence of 'old' with 'new' in a file. Fails if 'old' is empty, missing or ambiguous (matches more than once) — include enough context to be unique.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "old": { "type": "string" },
                            "new": { "type": "string" }
                        },
                        "required": ["path", "old", "new"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "grep",
                    "description": "Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to 100 matches or 50KB (whichever is hit first). Long lines are truncated to 500 chars. The pattern is a regular expression unless `literal` is true: `a|b` is an alternation, not the text \"a|b\", so pass `literal: true` for a name that contains regex characters.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string", "description": "Search pattern (regex or literal string)" },
                            "path": { "type": "string", "description": "Directory or file to search (default: current directory)" },
                            "glob": { "type": "string", "description": "Filter files by glob pattern, relative to path, e.g. '*.ts', 'src/**/*.ts' or '**/*.spec.ts'. A pattern without '/' matches file names at any depth" },
                            "ignoreCase": { "type": "boolean", "description": "Case-insensitive search (default: false)" },
                            "literal": { "type": "boolean", "description": "Treat pattern as literal string instead of regex (default: false)" },
                            "context": { "type": "integer", "description": "Number of lines to show before and after each match (default: 0)" },
                            "limit": { "type": "integer", "description": "Maximum number of matches to return (default: 100)" }
                        },
                        "required": ["pattern"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "list",
                    "description": "List the entries of one directory, like `ls`. A directory ends with '/'; entries are sorted and the output is capped. Use it to see what a directory holds before reading a file.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Directory to list (default: the working root)" },
                            "limit": { "type": "integer", "description": "Maximum entries to return (default: 200)" }
                        }
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "web_search",
                    "description": "Search the web and return a short list of titles, URLs and snippets. Tries the configured backends in order (THEGAN_SEARCH_BACKENDS: Tavily, SearxNG, DuckDuckGo, Wikipedia) and uses the first that yields results. Follow up with web_fetch to read a promising result.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "count": { "type": "integer", "description": "max results (default 8)" }
                        },
                        "required": ["query"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": "web_fetch",
                    "description": "Fetch a URL over http(s) and return its readable text (HTML is stripped of tags and scripts). Use it to read a page found with web_search, documentation, news, or any public URL.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "url": { "type": "string" },
                            "max_chars": { "type": "integer", "description": "cap on returned characters (default 20000)" }
                        },
                        "required": ["url"]
                    }
                }
            }),
        ];
        // A host's own tools come last: the built-ins keep the positions a
        // model has seen before, and a host tool is an addition, not a
        // replacement.
        specs.extend(self.custom.iter().map(|tool| tool.spec.clone()));
        specs
    }

    /// Execute a tool by name with raw JSON arguments; never fails, returns text.
    /// `cancel` lets a running `/stop` interrupt blocking tools (bash kills its
    /// child process; the rest return immediately).
    pub fn call(&self, name: &str, args: &str, cancel: &AtomicBool) -> String {
        if cancel.load(Ordering::Relaxed) {
            return "[cancelled]".into();
        }
        // The filter is enforced here as well as in `specs`: a model that
        // echoes a tool call from an earlier turn must not slip past it.
        if !self.enabled(name) {
            return format!("error: tool '{name}' is switched off");
        }
        let value: Value = match serde_json::from_str(args) {
            Ok(v) => v,
            Err(e) => return format!("error: invalid JSON arguments: {e}"),
        };
        let value = match self.confine(name, value) {
            Ok(v) => v,
            Err(e) => return e,
        };
        // A host tool is dispatched before the built-ins: it was added
        // deliberately, and its name is not one the binary would answer.
        if let Some(tool) = self.custom.iter().find(|tool| tool.name == name) {
            return (tool.handler)(&value);
        }
        let raw = match name {
            "bash" => bash::run(&value, cancel),
            "spawn" => spawn::run(&value, &self.jobs_root),
            "read" => read::run(&value),
            "write" => write::run(&value),
            "edit" => edit::run(&value),
            "grep" => grep::run(&value),
            "list" => list::run(&value),
            "web_search" => web::search(&value),
            "web_fetch" => web::fetch(&value),
            "send_file" => send_file::run(&value, self.sender.as_deref()),
            // MCP tools carry the `mcp__<server>__<tool>` prefix, so a built-in
            // name can never be shadowed by a remote one.
            #[cfg(feature = "mcp")]
            other if mcp::is_mcp_tool(other) => match &self.mcp {
                Some(pool) => {
                    let args = match mcp::parse_args(args) {
                        Ok(v) => v,
                        Err(e) => return format!("error: invalid MCP arguments: {e}"),
                    };
                    pool.call(other, &args, cancel)
                }
                None => "error: no MCP servers are configured".into(),
            },
            other => format!("error: unknown tool '{other}'"),
        };
        // bash keeps the tail (errors live at the bottom); the rest keep the head.
        cap(&raw, name == "bash")
    }

    /// Resolve a `path` argument of `read`/`grep`/`list` against the root and,
    /// when a file list is set, confine the call to exactly those files. This
    /// is the sandbox: a path that resolves outside the root — by being
    /// absolute, by climbing with `..`, or by a symlink — is refused, so a run
    /// cannot wander into a sibling worktree or the user's home. Anything that
    /// resolves inside the root is allowed, the root's own `.git` and ignored
    /// directories such as `target/` included. With a
    /// file list the scope is narrower still: a `read` of a file that is not on
    /// the list is refused, and `grep` and `list` are handed the listed files
    /// under the requested path, so they never see the rest of the tree.
    ///
    /// A `grep` or `list` with no path uses the root; a `read` with no path is
    /// left as it is, so the tool reports the missing argument instead of
    /// reading a directory. Tools other than these three are untouched.
    fn confine(&self, tool: &str, mut args: Value) -> Result<Value, String> {
        if !matches!(tool, "read" | "grep" | "list") {
            return Ok(args);
        }
        let Some(root) = &self.root else {
            return Ok(args);
        };
        // A root that does not exist yet cannot be canonicalized; fall back to
        // the path as given, and resolve the argument against it either way.
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let current = args.get("path").and_then(Value::as_str);
        let resolved = match current {
            Some(path) if !path.is_empty() && path != "." => {
                let path = std::path::Path::new(path);
                let joined = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    root.join(path)
                };
                // Resolve `.`, `..` and symlinks before the containment check,
                // so the check sees where the path really points. A path that
                // cannot be resolved is refused rather than passed through.
                let canon = joined
                    .canonicalize()
                    .map_err(|e| format!("error: {} cannot be resolved: {e}", joined.display()))?;
                if !canon.starts_with(&root) {
                    return Err(format!(
                        "error: {} is outside the reviewed tree {}",
                        canon.display(),
                        root.display()
                    ));
                }
                canon
            }
            Some(_) => root.clone(),
            None if tool == "grep" || tool == "list" => root.clone(),
            None => return Ok(args),
        };

        let Some(files) = &self.files else {
            set_path(&mut args, &resolved);
            return Ok(args);
        };

        // Strict mode: the listed files are the whole scope. Resolve each the
        // same way a `path` argument is, so a relative entry is read against
        // the root.
        let files: Vec<std::path::PathBuf> = files
            .iter()
            .map(|file| {
                let joined = if file.is_absolute() {
                    file.clone()
                } else {
                    root.join(file)
                };
                joined.canonicalize().unwrap_or(joined)
            })
            .collect();
        match tool {
            "read" => {
                if !files.iter().any(|file| file == &resolved) {
                    return Err(format!(
                        "error: {} is not one of the files under review",
                        resolved.display()
                    ));
                }
                set_path(&mut args, &resolved);
            }
            // `grep` and `list` are handed the listed files at or under the
            // requested path; they never read the directory, so nothing else
            // under it can show up. An empty list means nothing is in scope.
            _ => {
                let scope: Vec<String> = files
                    .iter()
                    .filter(|file| resolved == **file || file.starts_with(&resolved))
                    .map(|file| file.to_string_lossy().into_owned())
                    .collect();
                set_path(&mut args, &resolved);
                if let Some(object) = args.as_object_mut() {
                    object.insert("_files".into(), json!(scope));
                }
            }
        }
        Ok(args)
    }
}

/// Point a tool's `path` argument at a resolved path.
fn set_path(args: &mut Value, path: &std::path::Path) {
    if let Some(object) = args.as_object_mut() {
        object.insert(
            "path".into(),
            Value::String(path.to_string_lossy().into_owned()),
        );
    }
}

/// A list for a message, or the word for "nothing was given".
fn listed(names: &[String], empty: &str) -> String {
    if names.is_empty() {
        empty.to_string()
    } else {
        names.join(", ")
    }
}

/// The tool names of a list of advertised specs.
fn spec_names(specs: &[Value]) -> Vec<String> {
    specs
        .iter()
        .filter_map(|s| s["function"]["name"].as_str().map(str::to_string))
        .collect()
}

/// Whether one advertised spec survived the registry's filter.
fn spec_enabled(reg: &ToolRegistry, spec: &Value) -> bool {
    spec["function"]["name"]
        .as_str()
        .map(|n| reg.enabled(n))
        .unwrap_or(false)
}

/// Trim tool output to the line and byte caps, keeping the chosen end and
/// saying so, so the model knows it is not seeing everything.
fn cap(text: &str, from_end: bool) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let (kept, dropped): (Vec<&str>, usize) = if from_end {
        let start = total.saturating_sub(MAX_OUTPUT_LINES);
        (lines[start..].to_vec(), start)
    } else {
        let end = total.min(MAX_OUTPUT_LINES);
        (lines[..end].to_vec(), total - end)
    };

    let mut truncated = dropped > 0;
    let mut body = kept.join("\n");
    if body.len() > MAX_OUTPUT_BYTES {
        truncated = true;
        body = if from_end {
            let start = floor_boundary(&body, body.len() - MAX_OUTPUT_BYTES);
            body[start..].to_string()
        } else {
            let end = floor_boundary(&body, MAX_OUTPUT_BYTES);
            body[..end].to_string()
        };
    }

    if !truncated {
        return body;
    }
    if from_end {
        format!("[showing the end of the output; {total} lines total]\n…\n{body}")
    } else {
        format!("{body}\n…\n[output truncated; {total} lines total]")
    }
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Small helper for reading a string argument out of a tool-call object.
pub(crate) fn arg<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new(crate::config::data_dir().join("thegan").join("jobs"))
    }
}

impl ToolRegistry {
    /// Where `spawn` keeps its jobs. Used by `/jobs`.
    pub(crate) fn jobs_root(&self) -> &std::path::Path {
        &self.jobs_root
    }

    /// One line per configured MCP server, or `None` when none are configured.
    #[cfg(feature = "mcp")]
    pub(crate) fn mcp_health(&self) -> Option<String> {
        self.mcp.as_ref().map(|pool| pool.health())
    }

    /// Clone the pool handle for lock-free status reporting.
    #[cfg(feature = "mcp")]
    pub(crate) fn mcp_pool(&self) -> Option<Arc<mcp::Pool>> {
        self.mcp.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::{cap, ToolRegistry, MAX_OUTPUT_BYTES};
    use serde_json::{json, Value};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_host_tool_is_offered_and_dispatched() {
        let spec = json!({
            "type": "function",
            "function": { "name": "submit_findings", "parameters": { "type": "object" } }
        });
        let registry = ToolRegistry::new(std::env::temp_dir())
            .with_tool("submit_findings", spec, |args| format!("got {}", args["n"]))
            // A `--tools` list naming a host tool must not look like a typo.
            .with_filter(vec!["submit_findings".into()], Vec::new());
        assert_eq!(registry.names(), vec!["submit_findings".to_string()]);
        assert!(registry.filter_problem(None).is_none());
        let cancel = AtomicBool::new(false);
        assert_eq!(
            registry.call("submit_findings", r#"{"n":3}"#, &cancel),
            "got 3"
        );
    }

    #[test]
    fn a_root_confines_read_and_grep_to_the_tree() {
        let base = std::env::temp_dir().join(format!("thegan-sandbox-{}", std::process::id()));
        let root = base.join("root");
        let outside = base.join("outside.txt");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("a.rs"), "fn main() {}\n").unwrap();
        std::fs::write(&outside, "secret\n").unwrap();

        let registry = ToolRegistry::read_only(&root);
        // Only the read-only tools are offered, whatever the registry ships.
        assert!(registry.names().contains(&"read".to_string()));
        assert!(!registry.enabled("bash"));
        assert!(!registry.enabled("write"));

        let cancel = AtomicBool::new(false);
        // Inside the root: fine.
        let ok = registry.call("read", r#"{"path":"src/a.rs"}"#, &cancel);
        assert!(!ok.starts_with("error"), "{ok}");
        // An absolute path outside the root is refused.
        let outside_arg = json!({ "path": outside.to_string_lossy() }).to_string();
        let refused = registry.call("read", &outside_arg, &cancel);
        assert!(refused.contains("outside the reviewed tree"), "{refused}");
        // So is a climb with `..`.
        let climb = registry.call("read", r#"{"path":"../outside.txt"}"#, &cancel);
        assert!(climb.contains("outside the reviewed tree"), "{climb}");
        // And `grep` is held to the same root.
        let grep_arg =
            json!({ "pattern": "secret", "path": outside.to_string_lossy() }).to_string();
        let grep_refused = registry.call("grep", &grep_arg, &cancel);
        assert!(
            grep_refused.contains("outside the reviewed tree"),
            "{grep_refused}"
        );
        // `list` is offered with the other two, and held to the same root.
        assert!(registry.names().contains(&"list".to_string()));
        let list_arg = json!({ "path": outside.to_string_lossy() }).to_string();
        let list_refused = registry.call("list", &list_arg, &cancel);
        assert!(
            list_refused.contains("outside the reviewed tree"),
            "{list_refused}"
        );
        assert_eq!(registry.call("list", r#"{"path":"src"}"#, &cancel), "a.rs");
    }

    #[test]
    fn a_file_list_confines_the_read_only_tools() {
        let base = std::env::temp_dir().join(format!("thegan-strict-{}", std::process::id()));
        let root = base.join("root");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("src").join("b.rs"), "fn b() {}\n").unwrap();
        std::fs::write(root.join("secret.rs"), "hidden\n").unwrap();

        // Only `src/a.rs` is under review.
        let registry = ToolRegistry::read_only(&root).with_files(["src/a.rs"]);
        let cancel = AtomicBool::new(false);
        // The listed file reads.
        let ok = registry.call("read", r#"{"path":"src/a.rs"}"#, &cancel);
        assert!(!ok.starts_with("error"), "{ok}");
        // A file under the root but not on the list does not.
        let refused = registry.call("read", r#"{"path":"src/b.rs"}"#, &cancel);
        assert!(
            refused.contains("not one of the files under review"),
            "{refused}"
        );
        // `grep` searches only the listed file.
        let hits = registry.call("grep", r#"{"pattern":"fn"}"#, &cancel);
        assert!(hits.contains("a.rs"), "{hits}");
        assert!(!hits.contains("b.rs"), "{hits}");
        assert!(!hits.contains("secret"), "{hits}");
        // `list` shows only the listed file, and the directory that holds it.
        assert_eq!(registry.call("list", "{}", &cancel), "src/");
        assert_eq!(registry.call("list", r#"{"path":"src"}"#, &cancel), "a.rs");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_path_outside_the_root_cannot_be_read_through_a_symlink() {
        let base = std::env::temp_dir().join(format!("thegan-sandbox-link-{}", std::process::id()));
        let root = base.join("root");
        let outside = base.join("outside.txt");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&outside, "secret\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();

        let registry = ToolRegistry::read_only(&root);
        let cancel = AtomicBool::new(false);
        let arg = json!({ "path": "link.txt" }).to_string();
        let out = registry.call("read", &arg, &cancel);
        // On unix the symlink resolves outside and is refused; elsewhere the
        // fixture has no link, and the read simply fails or finds nothing.
        assert!(!out.contains("secret"), "{out}");
    }

    fn big() -> String {
        (1..=5000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn keeps_tail_with_marker() {
        let out = cap(&big(), true);
        assert!(out.ends_with("5000"));
        assert!(out.contains("lines total"));
        assert!(out.len() <= MAX_OUTPUT_BYTES + 256);
    }

    #[test]
    fn keeps_head_with_marker() {
        let out = cap(&big(), false);
        assert!(out.starts_with("1\n"));
        assert!(out.contains("output truncated"));
    }

    #[test]
    fn passes_small_through() {
        assert_eq!(cap("hello\nworld", true), "hello\nworld");
    }

    /// A channel stub: the registry only needs to know whether one exists.
    struct NoopSender;

    impl crate::config::Sender for NoopSender {
        fn send_file(
            &self,
            _path: &str,
            _caption: &str,
            _kind: crate::config::FileKind,
        ) -> Result<(i64, String), String> {
            Ok((1, "x".into()))
        }
    }

    fn names(specs: &[Value]) -> Vec<String> {
        specs
            .iter()
            .filter_map(|s| s["function"]["name"].as_str().map(str::to_string))
            .collect()
    }

    /// Without a chat the tool must not be advertised at all: the CLI has no
    /// Telegram, and a tool that can only fail wastes a turn and confuses the
    /// model with an error it cannot act on.
    #[test]
    fn send_file_is_offered_only_where_a_chat_exists() {
        let dir = std::env::temp_dir().join(format!("thegan-spec-{}", std::process::id()));
        let plain = ToolRegistry::new(dir.clone());
        assert!(!names(&plain.specs()).contains(&"send_file".to_string()));
        // The core tools are unaffected.
        assert!(names(&plain.specs()).contains(&"bash".to_string()));

        let with = ToolRegistry::new(dir).with_sender(std::sync::Arc::new(NoopSender));
        let specs = with.specs();
        assert!(names(&specs).contains(&"send_file".to_string()));
        let spec = specs
            .iter()
            .find(|s| s["function"]["name"] == "send_file")
            .expect("send_file spec");
        // The model needs a machine-readable enum, not prose about kinds.
        assert_eq!(
            spec["function"]["parameters"]["properties"]["kind"]["enum"],
            serde_json::json!(["document", "photo"])
        );
        assert_eq!(
            spec["function"]["parameters"]["required"],
            serde_json::json!(["path"])
        );

        // Dispatch reaches the sender through the same registry.
        let out = with.call("send_file", r#"{"path":"/tmp/x"}"#, &AtomicBool::new(false));
        assert!(out.contains("sent x"), "{out}");
    }

    #[test]
    fn a_filter_narrows_the_advertised_tools_and_the_dispatch() {
        let dir = std::env::temp_dir().join(format!("thegan-filter-{}", std::process::id()));
        // Allow-list: only what is named survives.
        let only_read = ToolRegistry::new(dir.clone())
            .with_filter(vec!["read".into(), "grep".into()], Vec::new());
        let mut offered = names(&only_read.specs());
        offered.sort();
        assert_eq!(offered, vec!["grep".to_string(), "read".to_string()]);
        assert!(only_read.enabled("read"));
        assert!(!only_read.enabled("bash"));
        // A disabled tool is refused instead of executed.
        let out = only_read.call("bash", r#"{"command":"true"}"#, &AtomicBool::new(false));
        assert!(out.contains("switched off"), "{out}");

        // Deny-list: everything except what is named.
        let no_write = ToolRegistry::new(dir.clone())
            .with_filter(Vec::new(), vec!["write".into(), "edit".into()]);
        assert!(no_write.enabled("read"));
        assert!(!no_write.enabled("write"));
        assert!(!names(&no_write.specs()).contains(&"edit".to_string()));

        // Deny wins over allow.
        let both = ToolRegistry::new(dir.clone())
            .with_filter(vec!["read".into(), "bash".into()], vec!["bash".into()]);
        assert!(both.enabled("read"));
        assert!(!both.enabled("bash"));

        // A trailing wildcard reaches a family, `*` reaches everything.
        let mcp_only =
            ToolRegistry::new(dir.clone()).with_filter(vec!["mcp__*".into()], Vec::new());
        assert!(mcp_only.enabled("mcp__fs__read_file"));
        assert!(!mcp_only.enabled("read"));
        assert!(ToolRegistry::new(dir)
            .with_filter(vec!["*".into()], Vec::new())
            .enabled("web_fetch"));
    }

    /// A typo must be caught before the run, not by the model discovering that
    /// it has no tools left.
    #[test]
    fn unknown_filter_names_are_reported() {
        let unknown = super::unknown_tool_names(
            &["read".into(), "reed".into()],
            &["mcp__x__y".into(), "web*".into()],
        );
        assert_eq!(unknown, vec!["reed".to_string()]);
    }

    /// A filter that keeps nothing must be refused before the run starts, not
    /// discovered by a model that has no tools left to call.
    #[test]
    fn a_filter_that_keeps_nothing_is_reported() {
        let dir = std::env::temp_dir().join(format!("thegan-empty-{}", std::process::id()));
        // No filter: nothing to report.
        assert!(ToolRegistry::new(dir.clone())
            .filter_problem(None)
            .is_none());
        // A narrow filter is fine.
        let fine = ToolRegistry::new(dir.clone()).with_filter(vec!["read".into()], Vec::new());
        assert!(fine.filter_problem(None).is_none());
        assert!(fine.names().contains(&"read".to_string()));

        // A wildcard that matches no tool: the exact trap a plain name check
        // cannot see, because `*` and `?` are legal in a filter entry.
        let broken = ToolRegistry::new(dir.clone()).with_filter(vec!["zzz*".into()], Vec::new());
        assert!(broken.names().is_empty());
        assert!(broken.all_names().contains(&"bash".to_string()));
        let problem = broken.filter_problem(None).expect("a problem");
        assert!(problem.contains("no tool enabled"), "{problem}");
        assert!(problem.contains("zzz*"), "{problem}");

        // Everything denied.
        let denied = ToolRegistry::new(dir.clone()).with_filter(Vec::new(), vec!["*".into()]);
        assert!(denied.filter_problem(None).is_some());

        // `memory` is offered by the agent, not the registry, so the caller
        // says whether it counts.
        let memory = ToolRegistry::new(dir).with_filter(vec!["memory".into()], Vec::new());
        assert!(memory.filter_problem(None).is_some());
        assert!(memory.filter_problem(Some("memory")).is_none());
    }

    #[test]
    fn file_guard_rejects_oversize_and_non_regular() {
        let d = std::env::temp_dir().join(format!("thegan-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // Directory: not a regular file.
        assert!(super::check_regular_file(d.to_str().unwrap()).is_err());
        // Oversize regular file.
        let big = d.join("big.bin");
        std::fs::write(&big, vec![0u8; (super::MAX_FILE_BYTES + 1) as usize]).unwrap();
        let err = super::check_regular_file(big.to_str().unwrap()).unwrap_err();
        assert!(err.contains("limit"), "{err}");
        // Small regular file passes.
        let small = d.join("small.txt");
        std::fs::write(&small, "hi").unwrap();
        assert!(super::check_regular_file(small.to_str().unwrap()).is_ok());
        // FIFO: must be rejected without opening it (would block forever).
        let fifo = d.join("pipe");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            assert!(super::check_regular_file(fifo.to_str().unwrap()).is_err());
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Reproduces finding F53 of the errwise review of 2026-12-10
/// (see `thegan-errwise-review/verification.md`). Fails while the defect exists.
#[cfg(test)]
mod errwise_findings {
    use super::*;

    /// F53: validation accepts `?` as a wildcard, but matching never
    /// implements it. `--deny-tools 'bash?'` passes validation and denies
    /// nothing, so the operator believes bash is off when it is not.
    #[test]
    fn errwise_f53_question_mark_is_either_rejected_or_matched() {
        let entry = "bas?".to_string();
        let accepted = unknown_tool_names(&[], std::slice::from_ref(&entry)).is_empty();
        let matches = filter_matches(&entry, "bash");
        assert!(
            !accepted || matches,
            "'{entry}' passes validation but matches no tool"
        );
    }

    /// The atomic write used by `edit` and `write` keeps a symlink a link and
    /// keeps the file's permissions.
    #[cfg(unix)]
    #[test]
    fn errwise_f45_atomic_write_keeps_symlinks_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("thegan-errwise-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.sh");
        let link = dir.join("link.sh");
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_file_atomically(link.to_str().unwrap(), "new").unwrap();

        let link_is_link = std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink();
        let content = std::fs::read_to_string(&real).unwrap();
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(link_is_link, "the symlink was replaced by a file");
        assert_eq!(content, "new");
        assert_eq!(mode, 0o750, "permissions lost");
        assert_eq!(leftovers, 2, "a temporary file was left behind");
    }
}
