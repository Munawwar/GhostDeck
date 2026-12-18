use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use ghostdeck_control::socket_path::{resolve_socket_path, SocketMode};
use ghostdeck_protocol::{V2Request, V2Response};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

mod agent_hooks;

const CLI_STATE_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const CLI_STATE_LOCK_RETRY: Duration = Duration::from_millis(25);
const GHOSTDECK_A2A_SKILL: &str = include_str!("../../../skills/ghostdeck-a2a/SKILL.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdFormat {
    Refs,
    Both,
    Uuids,
}

impl IdFormat {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "refs" => Ok(Self::Refs),
            "both" => Ok(Self::Both),
            "uuids" => Ok(Self::Uuids),
            _ => bail!("--id-format must be one of refs|both|uuids"),
        }
    }
}

#[derive(Debug, Clone)]
struct GlobalOptions {
    socket: Option<PathBuf>,
    socket_mode: SocketMode,
    json_output: bool,
    id_format: IdFormat,
    request: Option<String>,
    pretty: bool,
    command_args: Vec<String>,
}

#[derive(Debug)]
enum CommandOutput {
    Text(String),
    Json(Value),
}

struct Client {
    socket: PathBuf,
    seq: u64,
}

impl Client {
    fn new(socket: PathBuf) -> Self {
        Self { socket, seq: 0 }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq = self.seq.saturating_add(1);
        let request = V2Request {
            id: Some(Value::String(format!("cli-{}", self.seq))),
            method: method.to_string(),
            params,
        };
        self.send_request(request).await
    }

    async fn send_request(&self, request: V2Request) -> Result<Value> {
        let stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("failed to connect to socket {}", self.socket.display()))?;
        let (reader_half, mut writer_half) = stream.into_split();

        let mut payload = serde_json::to_string(&request).context("failed to encode request")?;
        payload.push('\n');

        writer_half
            .write_all(payload.as_bytes())
            .await
            .context("failed to write request")?;
        writer_half
            .flush()
            .await
            .context("failed to flush request")?;

        let mut reader = BufReader::new(reader_half);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .context("failed to read response")?;

        if line.trim().is_empty() {
            bail!("server returned an empty response");
        }

        let response: V2Response =
            serde_json::from_str(line.trim()).context("response was not valid v2 JSON")?;

        if response.ok {
            Ok(response.result.unwrap_or_else(|| json!({})))
        } else {
            let err = response
                .error
                .ok_or_else(|| anyhow!("server returned !ok without error payload"))?;
            if err.code == -32004 {
                bail!("not_found: {}", err.message);
            }
            bail!("{}: {}", err.code, err.message);
        }
    }
}

fn parse_global_args() -> Result<GlobalOptions> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    let mut socket: Option<PathBuf> = None;
    let mut socket_mode = SocketMode::Runtime;
    let mut json_output = false;
    let mut id_format = IdFormat::Refs;
    let mut request: Option<String> = None;
    let mut pretty = false;

    let mut command_start = 0usize;
    while command_start < args.len() {
        let arg = args[command_start].clone();
        if !arg.starts_with('-') {
            break;
        }
        match arg.as_str() {
            "--socket" => {
                let value = args
                    .get(command_start + 1)
                    .ok_or_else(|| anyhow!("--socket requires a value"))?;
                socket = Some(PathBuf::from(value));
                command_start += 2;
            }
            "--socket-mode" => {
                let value = args
                    .get(command_start + 1)
                    .ok_or_else(|| anyhow!("--socket-mode requires runtime|debug"))?;
                socket_mode = match value.as_str() {
                    "runtime" => SocketMode::Runtime,
                    "debug" => SocketMode::Debug,
                    _ => bail!("--socket-mode must be runtime or debug"),
                };
                command_start += 2;
            }
            "--json" => {
                json_output = true;
                command_start += 1;
            }
            "--id-format" => {
                let value = args
                    .get(command_start + 1)
                    .ok_or_else(|| anyhow!("--id-format requires refs|both|uuids"))?;
                id_format = IdFormat::parse(value)?;
                command_start += 2;
            }
            "--request" => {
                let value = args
                    .get(command_start + 1)
                    .ok_or_else(|| anyhow!("--request requires a JSON value"))?;
                request = Some(value.clone());
                command_start += 2;
            }
            "--pretty" => {
                pretty = true;
                command_start += 1;
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            _ => break,
        }
    }

    let command_args = args.split_off(command_start);

    Ok(GlobalOptions {
        socket,
        socket_mode,
        json_output,
        id_format,
        request,
        pretty,
        command_args,
    })
}

fn print_help() {
    println!(
        "ghostdeck CLI\n\nUsage: ghostdeck [--socket <path>] [--json] [--id-format refs|both|uuids] <command> [args...]\n       ghostdeck\n\nRunning `ghostdeck` with no arguments launches the GTK app.\n\nCommon commands:\n  identify [--workspace <id|ref>] [--surface <id|ref>]\n  list-panels [--workspace <id|ref>]\n  list-panes [--workspace <id|ref>]\n  list-workspaces\n  surface-health [--workspace <id|ref>]\n  send [--workspace <id|ref>] [--surface <id|ref>] <text>\n  send-key [--workspace <id|ref>] [--surface <id|ref>] <key>\n  new-workspace [--cwd <path>] [--command <text>]\n  close-workspace --workspace <id|ref>\n  sidebar-state --workspace <id|ref>\n  new-surface [--workspace <id|ref>]\n  rename-workspace [--workspace <id|ref>] <title>\n  rename-window [--workspace <id|ref>] <title>\n  rename-tab [--workspace <id|ref>] [--tab <id|ref>] <title>\n  read-screen [--workspace <id|ref>] [--surface <id|ref>] [--scrollback] [--lines <n>]\n  capture-pane (alias of read-screen)\n  tab-action --action <name> [--workspace <id|ref>] [--tab <id|ref>] [--title <text>]\n\nAgent integrations:\n  notify [--workspace <id|ref>] [--subtitle <text>] [--body <text>] <title>\n  hooks setup [agent] | hooks uninstall [agent] | hooks <agent> <event>\n  claude-hook | opencode-hook | gemini-hook --event <name> [--subtitle <text>] [--body <text>] [--title <text>]\n  agent-team [--agents codex,claude[,opencode,gemini,agy]] [--cwd <path>] [--no-launch] [--dry-run]\n      Adds peer surfaces in the caller's tab, launches each CLI\n      there, and writes AGENTS.md describing the <agent-msg>\n      XML protocol so peers can talk via\n      `ghostdeck send --surface <peer-surface-id> <envelope>`.\n"
    );
    println!(
        "  add-surface [--cwd <directory>] [--cmd <shell-command>]\n      Adds terminal surfaces to the caller's tab in columns of up to 3."
    );
    println!("  run --surface <id> --cmd <shell-command> | close-surface --surface <id>");
    println!("  skill setup [codex] | skill uninstall [codex]");
}

fn should_launch_host(opts: &GlobalOptions) -> bool {
    opts.command_args.is_empty()
        && opts.request.is_none()
        && opts.socket.is_none()
        && opts.socket_mode == SocketMode::Runtime
        && !opts.json_output
        && !opts.pretty
        && opts.id_format == IdFormat::Refs
}

fn host_binary_candidates(exe: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(bin_dir) = exe.parent() {
        if let Some(prefix) = bin_dir.parent() {
            candidates.push(prefix.join("libexec/ghostdeck/ghostdeck-host"));
        }

        let sibling_host = bin_dir.join("ghostdeck-host");
        if sibling_host != exe {
            candidates.push(sibling_host);
        }

        let sibling_dev_host = bin_dir.join("ghostdeck");
        if sibling_dev_host != exe {
            candidates.push(sibling_dev_host);
        }
    }

    candidates
}

fn resolve_host_binary() -> Result<PathBuf> {
    if let Ok(raw) = env::var("GHOSTDECK_HOST_BIN") {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
    }

    let exe = env::current_exe().context("failed to resolve current executable")?;
    host_binary_candidates(&exe)
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            anyhow!(
                "could not find ghostdeck host binary; expected ghostdeck-host next to the installed CLI"
            )
        })
}

fn launch_host() -> Result<()> {
    let host = resolve_host_binary()?;
    let err = Command::new(&host)
        .spawn()
        .with_context(|| format!("failed to launch {}", host.display()))?
        .wait()
        .with_context(|| format!("failed to wait for {}", host.display()))?;
    if err.success() {
        Ok(())
    } else {
        bail!("{} exited with {}", host.display(), err)
    }
}

fn get_string(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(raw) = value.get(*key) {
            match raw {
                Value::String(s) if !s.is_empty() => return Some(s.clone()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

fn handle_from_payload(value: &Value, id_key: &str, ref_key: &str) -> String {
    get_string(value, &[ref_key])
        .or_else(|| get_string(value, &[id_key]))
        .unwrap_or_default()
}

fn apply_id_format(value: &mut Value, id_format: IdFormat) {
    match value {
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in &keys {
                if key.ends_with("_id") {
                    let prefix = key.trim_end_matches("_id");
                    let ref_key = format!("{}_ref", prefix);
                    match id_format {
                        IdFormat::Refs => {
                            if map.contains_key(&ref_key) {
                                map.remove(key);
                            }
                        }
                        IdFormat::Uuids => {
                            if map.contains_key(key) {
                                map.remove(&ref_key);
                            }
                        }
                        IdFormat::Both => {}
                    }
                }
            }

            match id_format {
                IdFormat::Refs => {
                    if map.contains_key("ref") {
                        map.remove("id");
                    }
                }
                IdFormat::Uuids => {
                    if map.contains_key("id") {
                        map.remove("ref");
                    }
                }
                IdFormat::Both => {}
            }

            let child_keys: Vec<String> = map.keys().cloned().collect();
            for key in child_keys {
                if let Some(child) = map.get_mut(&key) {
                    apply_id_format(child, id_format);
                }
            }
        }
        Value::Array(list) => {
            for item in list {
                apply_id_format(item, id_format);
            }
        }
        _ => {}
    }
}

fn parse_opt(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find_map(|w| {
        if w[0] == name {
            Some(w[1].clone())
        } else {
            None
        }
    })
}

fn parse_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn positional_arg(args: &[String], index: usize) -> Option<String> {
    let mut position = 0usize;
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if arg == "--agent" {
            skip = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if position == index {
            return Some(arg.clone());
        }
        position += 1;
    }
    None
}

fn trailing_title(args: &[String]) -> Option<String> {
    let mut filtered: Vec<String> = Vec::new();
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if arg == "--workspace"
            || arg == "--tab"
            || arg == "--surface"
            || arg == "--pane"
            || arg == "--target-pane"
            || arg == "--action"
            || arg == "--title"
            || arg == "--url"
            || arg == "--cwd"
            || arg == "--command"
            || arg == "--direction"
            || arg == "--type"
            || arg == "--lines"
            || arg == "--timeout"
            || arg == "--timeout-ms"
            || arg == "--name"
            || arg == "--out"
            || arg == "--subtitle"
            || arg == "--body"
            || arg == "--message"
            || arg == "--event"
            || arg == "--agents"
            || arg == "--selector"
            || arg == "--text"
            || arg == "--attr"
            || arg == "--property"
            || arg == "--value"
            || arg == "--amount"
            || arg == "--unset"
        {
            skip = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        filtered.push(arg.clone());
    }
    if filtered.is_empty() {
        None
    } else {
        Some(filtered.join(" "))
    }
}

fn wait_signal_path(name: &str) -> PathBuf {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    PathBuf::from(format!("/tmp/ghostdeck-wait-for-{}.sig", sanitized))
}

fn read_json_map(path: &str) -> BTreeMap<String, String> {
    let raw = fs::read_to_string(path).unwrap_or_default();
    serde_json::from_str::<BTreeMap<String, String>>(&raw).unwrap_or_default()
}

fn write_json_map(path: &Path, map: &BTreeMap<String, String>) -> Result<()> {
    let encoded = serde_json::to_string_pretty(map).context("failed to encode json map")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), nonce));
    fs::write(&tmp, encoded).with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

fn socket_state_namespace(socket: &Path) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    socket.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn cli_state_dir(socket: &Path) -> PathBuf {
    env::temp_dir()
        .join("ghostdeck-cli")
        .join(socket_state_namespace(socket))
}

fn cli_state_path(socket: &Path, kind: &str) -> PathBuf {
    cli_state_dir(socket).join(format!("{kind}.json"))
}

fn cli_state_lock_path(socket: &Path, kind: &str) -> PathBuf {
    cli_state_dir(socket).join(format!("{kind}.lock"))
}

struct CliStateLock {
    path: PathBuf,
}

impl Drop for CliStateLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_cli_state_lock(socket: &Path, kind: &str) -> Result<CliStateLock> {
    let dir = cli_state_dir(socket);
    fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let lock_path = cli_state_lock_path(socket, kind);
    let deadline = Instant::now() + CLI_STATE_LOCK_TIMEOUT;
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => return Ok(CliStateLock { path: lock_path }),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                if Instant::now() >= deadline {
                    bail!("timed out acquiring CLI state lock {}", lock_path.display());
                }
                std::thread::sleep(CLI_STATE_LOCK_RETRY);
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to create CLI state lock {}", lock_path.display())
                });
            }
        }
    }
}

fn with_locked_json_map<T, F>(socket: &Path, kind: &str, update: F) -> Result<T>
where
    F: FnOnce(&mut BTreeMap<String, String>, &Path) -> Result<T>,
{
    let _lock = acquire_cli_state_lock(socket, kind)?;
    let path = cli_state_path(socket, kind);
    let path_str = path.to_string_lossy().to_string();
    let mut map = read_json_map(&path_str);
    update(&mut map, &path)
}

async fn resolve_current_workspace(client: &mut Client) -> Result<String> {
    let current = client.call("workspace.current", json!({})).await?;
    get_string(&current, &["workspace_id", "workspace_ref"])
        .ok_or_else(|| anyhow!("workspace.current returned no workspace handle"))
}

async fn call_in_workspace_scope(
    client: &mut Client,
    workspace: Option<String>,
    method: &str,
    params: Value,
) -> Result<Value> {
    if let Some(target) = workspace {
        let mut map = match params {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => bail!("{method} requires object params for workspace-scoped calls"),
        };
        map.entry("workspace_id".to_string())
            .or_insert(Value::String(target));
        return client.call(method, Value::Object(map)).await;
    }
    client.call(method, params).await
}

async fn run_identify(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace");
    let surface = parse_opt(args, "--surface");
    let no_caller = parse_flag(args, "--no-caller");

    let mut params = Map::new();
    if workspace.is_some() || surface.is_some() {
        let mut caller = Map::new();
        if let Some(workspace) = workspace {
            caller.insert("workspace_id".to_string(), Value::String(workspace));
        }
        if let Some(surface) = surface {
            caller.insert("surface_id".to_string(), Value::String(surface));
        }
        params.insert("caller".to_string(), Value::Object(caller));
    }

    let mut payload = client
        .call("system.identify", Value::Object(params))
        .await?;
    if no_caller {
        if let Some(map) = payload.as_object_mut() {
            map.remove("caller");
        }
    }
    Ok(payload)
}

async fn run_list(client: &mut Client, command: &str, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok())
        .filter(|value| !value.trim().is_empty());
    let params = if let Some(workspace) = workspace.as_ref() {
        json!({ "workspace_id": workspace })
    } else {
        json!({})
    };
    let method = match command {
        "list-panels" => "surface.list",
        "list-panes" => "pane.list",
        "list-workspaces" => "workspace.list",
        "surface-health" => "surface.health",
        _ => bail!("unsupported list command"),
    };
    let mut payload = client.call(method, params).await?;
    if let Some(workspace) = workspace.as_ref() {
        if let Some(map) = payload.as_object_mut() {
            if workspace.contains(':') {
                map.entry("workspace_ref".to_string())
                    .or_insert_with(|| Value::String(workspace.clone()));
            } else {
                map.entry("workspace_id".to_string())
                    .or_insert_with(|| Value::String(workspace.clone()));
            }
        }
    }
    Ok(payload)
}

fn render_list_text(command: &str, payload: &Value) -> String {
    match command {
        "list-panels" => {
            let rows = payload
                .get("surfaces")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                return "No surfaces".to_string();
            }
            rows.iter()
                .map(|row| {
                    let handle = handle_from_payload(row, "surface_id", "surface_ref");
                    let title = get_string(row, &["title"]).unwrap_or_default();
                    format!("{} {}", handle, title)
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "list-panes" => {
            let rows = payload
                .get("panes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                return "No panes".to_string();
            }
            rows.iter()
                .map(|row| {
                    let handle = handle_from_payload(row, "pane_id", "pane_ref");
                    let count = row
                        .get("surface_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    format!("{} surfaces={}", handle, count)
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "list-workspaces" => {
            let rows = payload
                .get("workspaces")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                return "No workspaces".to_string();
            }
            rows.iter()
                .map(|row| {
                    let handle = handle_from_payload(row, "workspace_id", "workspace_ref");
                    let title = get_string(row, &["title", "name"]).unwrap_or_default();
                    let selected = row
                        .get("selected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if selected {
                        format!("* {} {}", handle, title)
                    } else {
                        format!("  {} {}", handle, title)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "surface-health" => {
            let rows = payload
                .get("surfaces")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if rows.is_empty() {
                return "No surfaces".to_string();
            }
            rows.iter()
                .map(|row| {
                    let handle = handle_from_payload(row, "surface_id", "surface_ref");
                    let healthy = row.get("healthy").and_then(Value::as_bool).unwrap_or(true);
                    format!("{} healthy={}", handle, healthy)
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => "".to_string(),
    }
}

async fn run_send(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok())
        .filter(|s| !s.is_empty());
    let surface = parse_opt(args, "--surface").filter(|s| !s.is_empty());

    let text = trailing_title(args).ok_or_else(|| anyhow!("send requires text"))?;

    let mut params = Map::new();
    params.insert("text".to_string(), Value::String(text));
    if let Some(surface) = surface {
        params.insert("surface_id".to_string(), Value::String(surface));
    }

    call_in_workspace_scope(
        client,
        workspace,
        "surface.send_text",
        Value::Object(params),
    )
    .await
}

async fn run_send_key(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok())
        .filter(|s| !s.is_empty());
    let surface = parse_opt(args, "--surface").filter(|s| !s.is_empty());
    let key = trailing_title(args).ok_or_else(|| anyhow!("send-key requires key"))?;

    let mut params = Map::new();
    params.insert("key".to_string(), Value::String(key));
    if let Some(surface) = surface {
        params.insert("surface_id".to_string(), Value::String(surface));
    }

    call_in_workspace_scope(client, workspace, "surface.send_key", Value::Object(params)).await
}

/// `ghostdeck notify` — post a notification into the sidebar + toast overlay.
///
/// Usage:
///   ghostdeck notify [--workspace <id|ref>] [--subtitle <text>] [--body <text>] <title>
///   ghostdeck notify --title "..." --subtitle "..." --body "..."
///
/// Mirrors the `cmux notify` shape (title / subtitle / body). Title is
/// required; subtitle and body are optional. Falls back to the current
/// workspace via GHOSTDECK_WORKSPACE_ID when --workspace isn't given.
async fn run_notify(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| ghostdeck_env_value("GHOSTDECK_WORKSPACE_ID"))
        .filter(|s| !s.is_empty());

    // Title can be provided either via --title or as the trailing positional
    // (matching `ghostdeck send`'s ergonomics).
    let title = parse_opt(args, "--title")
        .or_else(|| trailing_title(args))
        .ok_or_else(|| anyhow!("notify requires a title"))?;

    let subtitle = parse_opt(args, "--subtitle").unwrap_or_default();
    let body = parse_opt(args, "--body")
        .or_else(|| parse_opt(args, "--message"))
        .unwrap_or_default();

    let mut params = Map::new();
    params.insert("title".to_string(), Value::String(title));
    if !subtitle.is_empty() {
        params.insert("subtitle".to_string(), Value::String(subtitle));
    }
    if !body.is_empty() {
        params.insert("body".to_string(), Value::String(body));
    }
    add_notification_origin(&mut params);

    call_in_workspace_scope(
        client,
        workspace,
        "notification.create",
        Value::Object(params),
    )
    .await
}

fn add_notification_origin(params: &mut Map<String, Value>) {
    if let (Some(pane_id), Some(tab_id)) = (
        ghostdeck_env_value("GHOSTDECK_PANE_ID"),
        ghostdeck_env_value("GHOSTDECK_TAB_ID"),
    ) {
        if let (Ok(pane_id), false) = (pane_id.parse::<u32>(), tab_id.is_empty()) {
            params.insert("pane_id".to_string(), Value::from(pane_id));
            params.insert("tab_id".to_string(), Value::String(tab_id));
        }
    }
}

// ---------------------------------------------------------------------------
// Agent hooks (claude-hook / opencode-hook / gemini-hook)
// ---------------------------------------------------------------------------
//
// These subcommands read a JSON hook event from stdin and translate it into
// a `notify` (and, eventually, log / progress) call so the GUI reflects
// agent activity in real time. Designed for direct wiring into Claude Code,
// OpenCode, and Gemini CLI's hook settings.
//
// Claude Code stdin schema (what we rely on):
//   {
//     "session_id": "...",
//     "transcript_path": "...",
//     "cwd": "...",
//     "hook_event_name": "Notification" | "Stop" | "SessionStart" | ...,
//     "message": "agent is waiting for input",     // Notification only
//     "tool_name": "...", "tool_input": {...},     // PreToolUse/PostToolUse
//     "tool_response": {...},                       // PostToolUse
//     "prompt": "..."                               // UserPromptSubmit
//   }
//
// OpenCode and Gemini use slightly different names; we fall back gracefully
// when fields are missing.

/// Pull a string field from the hook JSON, trying multiple keys.
fn hook_str<'a>(payload: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_hook_event(args: &[String], payload: &Value) -> String {
    parse_opt(args, "--event")
        .or_else(|| trailing_title(args))
        .or_else(|| hook_str(payload, &["hook_event_name", "event"]).map(str::to_owned))
        .unwrap_or_else(|| "event".to_string())
}

/// Run an agent hook: read JSON from stdin, synthesize a notification.
///
/// Args:
///   [event_name] — optional positional, e.g. "Notification", "Stop".
///                  If omitted, we read `hook_event_name` from the JSON.
async fn run_agent_hook(
    client: &mut Client,
    agent: agent_hooks::AgentKind,
    args: &[String],
) -> Result<Value> {
    use std::io::Read;

    // Read stdin (hook JSON). If stdin is empty or not JSON, treat as
    // minimal event so we still post *something*.
    let mut raw = String::new();
    let _ = std::io::stdin().read_to_string(&mut raw);
    let raw = raw.trim();
    let payload: Value = if raw.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(raw).unwrap_or_else(|_| json!({ "raw": raw }))
    };

    // Explicit --event or positional event beats the JSON field.
    let event = parse_hook_event(args, &payload);

    let store = agent_hooks::AgentHookSessionStore::new(agent);
    persist_agent_hook_session(agent, &store, args, &payload, &event)?;

    let mut params = Map::new();
    add_notification_origin(&mut params);
    // Tells the host this tab's Claude reports through hooks, so it can drop
    // Claude's built-in generic notification without touching Claude's config.
    if agent == agent_hooks::AgentKind::Claude
        && canonical_hook_event_name(&event) == Some("SessionStart")
    {
        let _ = client
            .call("agent.hooks_active", Value::Object(params.clone()))
            .await;
    }

    let workspace = parse_opt(args, "--workspace")
        .or_else(|| ghostdeck_env_value("GHOSTDECK_WORKSPACE_ID"))
        .filter(|s| !s.is_empty());
    // agy names each conversation but never sends a terminal title, so show
    // that name the way Claude and Codex set theirs.
    let agy_title = (agent == agent_hooks::AgentKind::Antigravity)
        .then(|| hook_str(&payload, &["conversationId"]))
        .flatten()
        .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .and_then(|id| {
            let path = format!(".gemini/antigravity-cli/annotations/{id}.pbtxt");
            fs::read_to_string(dirs::home_dir()?.join(path)).ok()
        })
        .and_then(|annotation| text_proto_string(&annotation, "title"));
    if let (Some(title), Some(surface)) = (agy_title, ghostdeck_env_value("GHOSTDECK_SURFACE_ID")) {
        let _ = call_in_workspace_scope(
            client,
            workspace.clone(),
            "surface.set_title",
            json!({ "surface_id": surface, "title": title }),
        )
        .await;
    }

    if let Some((title, body)) = agent_hook_notification(agent, &event, &payload) {
        params.insert("title".to_string(), Value::String(title));
        if !body.is_empty() {
            params.insert("body".to_string(), Value::String(body));
        }
        let _ = call_in_workspace_scope(
            client,
            workspace,
            "notification.create",
            Value::Object(params),
        )
        .await;
    }

    Ok(agent_hook_output(agent, &event, &payload))
}

/// A top-level string field from a protobuf text-format file, unescaped.
fn text_proto_string(text: &str, field: &str) -> Option<String> {
    let key = format!("{field}:\"");
    let (at, _) = text.match_indices(&key).find(|(at, _)| {
        text[..*at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || c == '{')
    })?;
    let mut bytes = text.as_bytes()[at + key.len()..].iter().copied().peekable();
    let mut out = Vec::new();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
            b'\\' => out.push(match bytes.next()? {
                b'n' => b'\n',
                b't' => b'\t',
                digit @ b'0'..=b'7' => {
                    let mut value = u32::from(digit - b'0');
                    for _ in 0..2 {
                        let Some(next @ b'0'..=b'7') = bytes.peek().copied() else {
                            break;
                        };
                        value = value * 8 + u32::from(next - b'0');
                        bytes.next();
                    }
                    value as u8
                }
                other => other,
            }),
            _ => out.push(byte),
        }
    }
    None
}

/// Title + body to show for a hook event, or `None` when it should stay silent.
fn agent_hook_notification(
    agent: agent_hooks::AgentKind,
    event: &str,
    payload: &Value,
) -> Option<(String, String)> {
    let label = agent.label();
    // Codex already sends a descriptive notification of its own.
    if agent == agent_hooks::AgentKind::Codex {
        return None;
    }
    match event {
        // These only track sessions.
        "SessionStart" | "session-start" | "UserPromptSubmit" | "prompt-submit" | "SessionEnd"
        | "session-end" | "Cleanup" | "cleanup" | "restore-exit" | "restore-resume" => None,
        // The Stop notification already covered this turn.
        "Notification" | "notification"
            if hook_str(payload, &["notification_type"]) == Some("idle_prompt") =>
        {
            None
        }
        "Notification" | "notification" => Some((
            format!("{label} needs you"),
            hook_str(payload, &["message", "notification"])
                .unwrap_or("waiting for input")
                .to_owned(),
        )),
        // The user is right there when they cancel (agy).
        "Stop" | "stop" if hook_str(payload, &["terminationReason"]) == Some("USER_CANCELED") => {
            None
        }
        "Stop" | "stop" | "SubagentStop" => Some((
            format!("{label} finished"),
            hook_str(payload, &["last_assistant_message", "message", "reason"])
                .map(str::to_owned)
                .or_else(|| {
                    // agy only points at its transcript: the reply is the last
                    // model step with text.
                    let transcript = fs::read_to_string(hook_str(payload, &["transcriptPath"])?);
                    transcript.ok()?.lines().rev().find_map(|line| {
                        let step: Value = serde_json::from_str(line).ok()?;
                        (step["type"] == "PLANNER_RESPONSE")
                            .then(|| step["content"].as_str().map(str::to_owned))
                            .flatten()
                            .filter(|text| !text.trim().is_empty())
                    })
                })
                .as_deref()
                .unwrap_or("task complete")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect(),
        )),
        "PreToolUse" | "PostToolUse" => Some((
            format!(
                "{label}: {}",
                hook_str(payload, &["tool_name"]).unwrap_or("tool")
            ),
            hook_str(payload, &["tool_input", "summary"])
                .unwrap_or("")
                .to_owned(),
        )),
        other => Some((
            format!("{label}: {other}"),
            hook_str(payload, &["message", "summary"])
                .unwrap_or("")
                .to_owned(),
        )),
    }
}

fn agent_hook_output(agent: agent_hooks::AgentKind, event: &str, payload: &Value) -> Value {
    // agy parses hook stdout strictly via protojson and rejects unknown fields
    // like `continue`; an empty object is valid for SessionStart, PreInvocation,
    // and Stop.
    if agent == agent_hooks::AgentKind::Antigravity {
        return json!({});
    }

    let canonical_event = canonical_hook_event_name(event);
    let mut output = Map::new();
    output.insert("continue".to_string(), Value::Bool(true));
    output.insert("suppressOutput".to_string(), Value::Bool(false));

    if matches!(canonical_event, Some("SessionStart" | "UserPromptSubmit")) {
        let mut specific = Map::new();
        specific.insert(
            "hookEventName".to_string(),
            Value::String(
                canonical_event
                    .expect("matched canonical event")
                    .to_string(),
            ),
        );
        if let Some(context) = hook_additional_context(payload) {
            specific.insert("additionalContext".to_string(), Value::String(context));
        }
        output.insert("hookSpecificOutput".to_string(), Value::Object(specific));
    }

    Value::Object(output)
}

fn canonical_hook_event_name(event: &str) -> Option<&'static str> {
    match event {
        "SessionStart" | "session-start" => Some("SessionStart"),
        "UserPromptSubmit" | "prompt-submit" => Some("UserPromptSubmit"),
        "Stop" | "stop" | "Notification" | "notification" => Some("Stop"),
        "SessionEnd" | "session-end" => None,
        "Cleanup" | "cleanup" | "restore-exit" => None,
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentHookPersistenceAction {
    Upsert,
    Preserve,
    MarkExited,
    MarkResumed,
    Remove,
}

fn agent_hook_persistence_action(
    agent: agent_hooks::AgentKind,
    event: &str,
    payload: &Value,
) -> AgentHookPersistenceAction {
    match event {
        "Cleanup" | "cleanup" | "restore-exit" => AgentHookPersistenceAction::Remove,
        "restore-resume" => AgentHookPersistenceAction::MarkResumed,
        // The user quit on purpose: still restore it if the terminal is left
        // untouched, but the host forgets it once another command runs there.
        // Anything else (e.g. the window closing) is restored as is. Codex
        // only sends this event when quit on purpose, always as "other".
        "SessionEnd" | "session-end"
            if agent == agent_hooks::AgentKind::Codex
                || matches!(
                    hook_str(payload, &["reason"]),
                    Some("prompt_input_exit" | "logout")
                ) =>
        {
            AgentHookPersistenceAction::MarkExited
        }
        "SessionEnd" | "session-end" => AgentHookPersistenceAction::Preserve,
        _ => AgentHookPersistenceAction::Upsert,
    }
}

fn hook_additional_context(payload: &Value) -> Option<String> {
    hook_str(payload, &["additional_context", "additionalContext"])
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
}

fn persist_agent_hook_session(
    agent: agent_hooks::AgentKind,
    store: &agent_hooks::AgentHookSessionStore,
    args: &[String],
    payload: &Value,
    event: &str,
) -> Result<()> {
    let Some(session_id) = hook_session_id(payload) else {
        write_agent_hook_debug(
            agent,
            event,
            "skip_missing_session_id",
            &json!({
                "payload_keys": payload_keys(payload),
                "has_claude_code_session_env": ghostdeck_env_value("CLAUDE_CODE_SESSION_ID").is_some(),
                "has_claude_session_env": ghostdeck_env_value("CLAUDE_SESSION_ID").is_some(),
            }),
        );
        return Ok(());
    };

    let _lock = store.lock()?;
    let (outcome, result) = match agent_hook_persistence_action(agent, event, payload) {
        AgentHookPersistenceAction::Upsert => ("", Ok(())),
        AgentHookPersistenceAction::Preserve => ("preserved", Ok(())),
        AgentHookPersistenceAction::Remove => ("removed", store.remove(&session_id)),
        action @ (AgentHookPersistenceAction::MarkExited
        | AgentHookPersistenceAction::MarkResumed) => {
            let exited = action == AgentHookPersistenceAction::MarkExited;
            (
                if exited {
                    "marked_exited"
                } else {
                    "marked_resumed"
                },
                store.lookup(&session_id).and_then(|record| match record {
                    // A resumed agent's old pid is dead; the next hook reports the new one.
                    Some(record) => store.upsert(
                        agent_hooks::AgentHookSessionRecord {
                            exited_at: exited.then(agent_hooks::now_seconds),
                            pid: record.pid.filter(|_| exited),
                            ..record
                        },
                        false,
                    ),
                    None => Ok(()),
                }),
            )
        }
    };
    if !outcome.is_empty() {
        if result.is_ok() {
            write_agent_hook_debug(
                agent,
                event,
                outcome,
                &json!({
                    "session_id": session_id,
                    "payload_keys": payload_keys(payload),
                }),
            );
        }
        return result;
    }

    let payload_cwd = hook_str(payload, &["cwd", "working_directory", "directory"]);
    let detached = ghostdeck_env_value("GHOSTDECK_SURFACE_ID")
        .is_none()
        .then(|| {
            let taken = store.live_surfaces_except(&session_id).unwrap_or_default();
            detached_agent_process(agent, &session_id, payload_cwd, &taken)
        })
        .flatten();
    let detached_env = |name: &str| {
        detached
            .as_ref()
            .and_then(|(_, environ)| env_value_from_environ(environ, name))
    };
    let workspace_id = parse_opt(args, "--workspace")
        .or_else(|| ghostdeck_env_value("GHOSTDECK_WORKSPACE_ID"))
        .or_else(|| detached_env("GHOSTDECK_WORKSPACE_ID"))
        .filter(|value| !value.trim().is_empty());
    let surface_id = parse_opt(args, "--surface")
        .or_else(|| ghostdeck_env_value("GHOSTDECK_SURFACE_ID"))
        .or_else(|| detached_env("GHOSTDECK_SURFACE_ID"))
        .filter(|value| !value.trim().is_empty());
    let (Some(workspace_id), Some(surface_id)) = (workspace_id, surface_id) else {
        write_agent_hook_debug(
            agent,
            event,
            "skip_missing_ghostdeck_target",
            &json!({
                "session_id": session_id,
                "has_workspace_arg": parse_opt(args, "--workspace").is_some(),
                "has_surface_arg": parse_opt(args, "--surface").is_some(),
                "has_workspace_env": ghostdeck_env_value("GHOSTDECK_WORKSPACE_ID").is_some(),
                "has_surface_env": ghostdeck_env_value("GHOSTDECK_SURFACE_ID").is_some(),
                "payload_keys": payload_keys(payload),
            }),
        );
        return Ok(());
    };

    let existing = store.lookup(&session_id)?;
    // Only a real start sets the directory: later payloads, compaction's
    // SessionStart included, report wherever the agent's shell tool has cd'ed
    // to, which is not where it should resume.
    let starting = canonical_hook_event_name(event) == Some("SessionStart")
        && hook_str(payload, &["source"]) != Some("compact");
    let kept = existing.as_ref().filter(|_| !starting);
    let cwd = kept
        .and_then(|record| record.cwd.clone())
        .or_else(|| payload_cwd.map(str::to_string))
        .or_else(|| existing.as_ref().and_then(|record| record.cwd.clone()));
    let pid = hook_str(payload, &["pid"])
        .and_then(|value| value.parse::<u32>().ok())
        .or_else(|| agent_ancestor_pid(agent))
        .or_else(|| detached.as_ref().map(|(pid, _)| *pid))
        .or_else(|| existing.as_ref().and_then(|record| record.pid));
    let launch_command = kept
        .and_then(|record| record.launch_command.clone())
        .or_else(|| agent_hooks::launch_record_from_env(agent, cwd.as_deref()))
        .or_else(|| {
            existing
                .as_ref()
                .and_then(|record| record.launch_command.clone())
        });

    // Permission prompts and auto-compaction happen mid-turn: keep the state.
    let was_idle = existing.as_ref().is_some_and(|record| record.idle);
    let idle = match event {
        "UserPromptSubmit" | "prompt-submit" => false,
        "Stop" | "stop" => true,
        _ if starting => true,
        _ => hook_str(payload, &["notification_type"]) == Some("idle_prompt") || was_idle,
    };
    let record = agent_hooks::AgentHookSessionRecord {
        session_id,
        workspace_id,
        surface_id,
        cwd,
        pid,
        launch_command,
        updated_at: agent_hooks::now_seconds(),
        exited_at: None,
        idle,
    };
    // agy sends no SessionStart on resume, so a session first seen here is new too.
    let result = store.upsert(record, starting || existing.is_none());
    if result.is_ok() {
        write_agent_hook_debug(
            agent,
            event,
            "upserted",
            &json!({
                "payload_keys": payload_keys(payload),
            }),
        );
    }
    result
}

fn hook_session_id(payload: &Value) -> Option<String> {
    hook_str(
        payload,
        &["session_id", "sessionId", "sessionID", "conversationId"],
    )
    .map(str::to_string)
    .or_else(|| ghostdeck_env_value("CLAUDE_CODE_SESSION_ID"))
    .or_else(|| ghostdeck_env_value("CLAUDE_SESSION_ID"))
    .or_else(|| hook_session_id_from_transcript(payload))
    .filter(|value| !value.trim().is_empty())
}

fn hook_session_id_from_transcript(payload: &Value) -> Option<String> {
    let transcript = hook_str(
        payload,
        &["transcript_path", "transcriptPath", "transcript"],
    )?;
    Path::new(transcript)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
        .filter(|value| !value.trim().is_empty())
}

fn payload_keys(payload: &Value) -> Vec<String> {
    payload
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

fn write_agent_hook_debug(
    agent: agent_hooks::AgentKind,
    event: &str,
    outcome: &str,
    details: &Value,
) {
    let Some(dir) = agent_hook_debug_dir() else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("agent-hook-debug.jsonl");
    let line = json!({
        "time": agent_hooks::now_seconds(),
        "agent": agent.store_name(),
        "event": event,
        "outcome": outcome,
        "details": details,
    });
    if let Ok(mut encoded) = serde_json::to_vec(&line) {
        encoded.push(b'\n');
        let _ = append_debug_line(&path, &encoded);
    }
}

fn agent_hook_debug_dir() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("GHOSTDECK_AGENT_HOOK_STATE_DIR") {
        return Some(PathBuf::from(dir));
    }
    dirs::state_dir()
        .map(|dir| dir.join("ghostdeck"))
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/state/ghostdeck")))
}

fn append_debug_line(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to append {}", path.display()))
}

fn ghostdeck_env_value(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| ancestor_env_value(name))
}

/// The hook's ancestors, up to (not including) a shared daemon such as
/// Codex's app-server, which runs hooks for every terminal.
#[cfg(target_os = "linux")]
fn hook_ancestors() -> impl Iterator<Item = u32> {
    std::iter::successors(proc_parent_pid(std::process::id()), |pid| {
        proc_parent_pid(*pid)
    })
    .take(8)
    .take_while(|pid| {
        *pid > 1
            && !fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|raw| raw.split(|byte| *byte == 0).any(|arg| arg == b"app-server"))
    })
}

#[cfg(target_os = "linux")]
fn agent_ancestor_pid(agent: agent_hooks::AgentKind) -> Option<u32> {
    hook_ancestors().find(|pid| proc_identity_contains(*pid, agent.store_name()))
}

#[cfg(not(target_os = "linux"))]
fn agent_ancestor_pid(_agent: agent_hooks::AgentKind) -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn proc_identity_contains(pid: u32, needle: &str) -> bool {
    // Match the program (argv[0], or argv[1] for `node agent.js`), not the
    // whole command line: the hook's own `sh -c '… hooks claude …'` wrapper
    // mentions the agent too, and it exits right after the hook.
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    raw.split(|byte| *byte == 0)
        .take(2)
        .filter_map(|arg| std::str::from_utf8(arg).ok())
        .filter_map(|arg| Path::new(arg).file_name()?.to_str())
        .any(|name| name.to_ascii_lowercase().contains(needle))
}

#[cfg(target_os = "linux")]
fn ancestor_env_value(name: &str) -> Option<String> {
    hook_ancestors().find_map(|pid| proc_env_value(pid, name))
}

#[cfg(not(target_os = "linux"))]
fn ancestor_env_value(_name: &str) -> Option<String> {
    None
}

/// Codex's remote-control daemon runs hooks outside the terminal, so neither
/// the hook's environment nor its ancestors name the GhostDeck surface. Find
/// the agent's terminal process instead: the one resuming this session, else
/// the one in the session's directory. Among several surfaces, skip those
/// whose agent runs another session; still several means unknown.
#[cfg(target_os = "linux")]
fn detached_agent_process(
    agent: agent_hooks::AgentKind,
    session_id: &str,
    cwd: Option<&str>,
    taken: &[String],
) -> Option<(u32, Vec<u8>)> {
    let candidates: Vec<(u32, Vec<u8>, String)> = fs::read_dir("/proc")
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| proc_identity_contains(*pid, agent.store_name()))
        .filter_map(|pid| {
            let environ = fs::read(format!("/proc/{pid}/environ")).ok()?;
            let surface = env_value_from_environ(&environ, "GHOSTDECK_SURFACE_ID")?;
            Some((pid, environ, surface))
        })
        .collect();
    let resuming = |pid: u32| {
        fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|raw| {
            raw.split(|byte| *byte == 0)
                .any(|arg| arg == session_id.as_bytes())
        })
    };
    let in_cwd = |pid: u32| {
        cwd.is_some_and(|cwd| {
            fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|dir| dir == Path::new(cwd))
        })
    };
    // The npm shim and its native binary both match, in the same surface.
    let single = |matches: &[&(u32, Vec<u8>, String)]| {
        let first = matches.first()?;
        matches
            .iter()
            .all(|(_, _, surface)| *surface == first.2)
            .then(|| (first.0, first.1.clone()))
    };
    let unique = |matches: Vec<&(u32, Vec<u8>, String)>| {
        single(&matches).or_else(|| {
            let free: Vec<_> = matches
                .into_iter()
                .filter(|c| !taken.contains(&c.2))
                .collect();
            single(&free)
        })
    };
    let pick =
        |test: &dyn Fn(u32) -> bool| unique(candidates.iter().filter(|c| test(c.0)).collect());
    pick(&resuming).or_else(|| pick(&in_cwd))
}

#[cfg(not(target_os = "linux"))]
fn detached_agent_process(
    _agent: agent_hooks::AgentKind,
    _session_id: &str,
    _cwd: Option<&str>,
    _taken: &[String],
) -> Option<(u32, Vec<u8>)> {
    None
}

#[cfg(target_os = "linux")]
fn proc_parent_pid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_parent_pid(&stat)
}

#[cfg(target_os = "linux")]
fn parse_proc_stat_parent_pid(stat: &str) -> Option<u32> {
    let close = stat.rfind(')')?;
    let mut fields = stat.get(close + 2..)?.split_whitespace();
    fields.next()?;
    fields.next()?.parse().ok()
}

#[cfg(target_os = "linux")]
fn proc_env_value(pid: u32, name: &str) -> Option<String> {
    let environ = fs::read(format!("/proc/{pid}/environ")).ok()?;
    env_value_from_environ(&environ, name)
}

fn env_value_from_environ(environ: &[u8], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    environ
        .split(|byte| *byte == 0)
        .filter_map(|part| std::str::from_utf8(part).ok())
        .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_string))
        .filter(|value| !value.trim().is_empty())
}

async fn run_hooks_command(
    client: &mut Client,
    args: &[String],
    json_output: bool,
) -> Result<CommandOutput> {
    let Some(first) = args.first().map(String::as_str) else {
        bail!(
            "Usage: ghostdeck hooks setup [agent]|uninstall [agent]|<agent> install|uninstall|<event>"
        );
    };

    match first {
        "setup" | "install" => {
            let target = parse_opt(args, "--agent").or_else(|| positional_arg(args, 1));
            let installed = install_hook_targets(target.as_deref())?;
            return hooks_summary_output("installed", installed, json_output);
        }
        "uninstall" => {
            let target = parse_opt(args, "--agent").or_else(|| positional_arg(args, 1));
            let changed = uninstall_hook_targets(target.as_deref())?;
            return hooks_summary_output("uninstalled", changed, json_output);
        }
        _ => {}
    }

    let agent = agent_hooks::AgentKind::from_hook_name(first)
        .ok_or_else(|| anyhow!("unknown hooks target: {first}"))?;
    let rest = &args[1..];
    match rest.first().map(String::as_str) {
        Some("install") => {
            install_hook_target(agent)?;
            hooks_summary_output(
                "installed",
                vec![agent.store_name().to_string()],
                json_output,
            )
        }
        Some("uninstall") => {
            uninstall_hook_target(agent)?;
            hooks_summary_output(
                "uninstalled",
                vec![agent.store_name().to_string()],
                json_output,
            )
        }
        _ => {
            let payload = run_agent_hook(client, agent, rest).await?;
            if json_output {
                Ok(CommandOutput::Json(payload))
            } else {
                Ok(CommandOutput::Text("OK".to_string()))
            }
        }
    }
}

fn hooks_summary_output(
    action: &str,
    agents: Vec<String>,
    json_output: bool,
) -> Result<CommandOutput> {
    if json_output {
        Ok(CommandOutput::Json(json!({
            "action": action,
            "agents": agents,
        })))
    } else {
        Ok(CommandOutput::Text(format!(
            "OK {action}: {}",
            if agents.is_empty() {
                "none".to_string()
            } else {
                agents.join(", ")
            }
        )))
    }
}

fn install_hook_targets(target: Option<&str>) -> Result<Vec<String>> {
    let agents = target
        .map(|name| {
            agent_hooks::AgentKind::from_hook_name(name)
                .ok_or_else(|| anyhow!("unknown hooks target: {name}"))
                .map(|agent| vec![agent])
        })
        .transpose()?
        .unwrap_or_else(default_hook_targets);

    let mut installed = Vec::new();
    for agent in agents {
        install_hook_target(agent)?;
        installed.push(agent.store_name().to_string());
    }
    Ok(installed)
}

fn uninstall_hook_targets(target: Option<&str>) -> Result<Vec<String>> {
    let agents = target
        .map(|name| {
            agent_hooks::AgentKind::from_hook_name(name)
                .ok_or_else(|| anyhow!("unknown hooks target: {name}"))
                .map(|agent| vec![agent])
        })
        .transpose()?
        .unwrap_or_else(default_hook_targets);

    let mut changed = Vec::new();
    for agent in agents {
        uninstall_hook_target(agent)?;
        changed.push(agent.store_name().to_string());
    }
    Ok(changed)
}

fn default_hook_targets() -> Vec<agent_hooks::AgentKind> {
    vec![
        agent_hooks::AgentKind::Codex,
        agent_hooks::AgentKind::Claude,
        agent_hooks::AgentKind::Gemini,
        agent_hooks::AgentKind::Antigravity,
    ]
}

fn install_hook_target(agent: agent_hooks::AgentKind) -> Result<()> {
    match agent {
        agent_hooks::AgentKind::Codex => install_json_hooks(
            &codex_hooks_path(),
            agent,
            &[
                ("SessionStart", "session-start"),
                ("UserPromptSubmit", "prompt-submit"),
                ("Stop", "stop"),
                ("SessionEnd", "session-end"),
            ],
        ),
        agent_hooks::AgentKind::Claude => install_json_hooks(
            &claude_settings_path(),
            agent,
            &[
                ("SessionStart", "session-start"),
                ("UserPromptSubmit", "prompt-submit"),
                ("Stop", "stop"),
                ("Notification", "notification"),
                ("SessionEnd", "session-end"),
            ],
        ),
        agent_hooks::AgentKind::OpenCode => install_opencode_plugin(),
        agent_hooks::AgentKind::Gemini => install_json_hooks(
            &gemini_settings_path(),
            agent,
            &[
                ("SessionStart", "session-start"),
                ("BeforeAgent", "prompt-submit"),
                ("AfterAgent", "stop"),
                ("SessionEnd", "session-end"),
            ],
        ),
        // agy maps hook names to events with flat handler lists. It has no
        // end/notification events, and PreToolUse is left out on purpose: agy
        // denies the tool call when a hook doesn't return a decision.
        agent_hooks::AgentKind::Antigravity => {
            let path = antigravity_hooks_path();
            let mut root = read_json_object(&path)?;
            let mut spec = Map::new();
            for (agy_event, event) in [
                ("SessionStart", "session-start"),
                ("PreInvocation", "prompt-submit"),
                ("Stop", "stop"),
            ] {
                let handler = json!({
                    "type": "command",
                    "command": hook_command(agent, event)?,
                    "timeout": hook_timeout(agent),
                });
                spec.insert(agy_event.to_string(), json!([handler]));
            }
            root.insert("ghostdeck".to_string(), Value::Object(spec));
            write_json_object(&path, &root)
        }
    }
}

fn uninstall_hook_target(agent: agent_hooks::AgentKind) -> Result<()> {
    match agent {
        agent_hooks::AgentKind::Codex => uninstall_json_hooks(&codex_hooks_path(), agent),
        agent_hooks::AgentKind::Claude => uninstall_json_hooks(&claude_settings_path(), agent),
        agent_hooks::AgentKind::OpenCode => {
            let path = opencode_plugin_path();
            if path.exists() {
                fs::remove_file(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
            }
            opencode_config_unregister_plugin()
        }
        agent_hooks::AgentKind::Gemini => uninstall_json_hooks(&gemini_settings_path(), agent),
        agent_hooks::AgentKind::Antigravity => {
            let path = antigravity_hooks_path();
            if !path.exists() {
                return Ok(());
            }
            let mut root = read_json_object(&path)?;
            root.remove("ghostdeck");
            write_json_object(&path, &root)
        }
    }
}

fn run_skill_command(args: &[String], json_output: bool) -> Result<CommandOutput> {
    let Some(action) = args.first().map(String::as_str) else {
        bail!("Usage: ghostdeck skill setup [codex]|uninstall [codex]");
    };
    if args.get(1).is_some_and(|agent| agent != "codex") || args.len() > 2 {
        bail!("GhostDeck currently supports installing its skill for Codex only");
    }
    let path = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".agents/skills/ghostdeck-a2a/SKILL.md");
    let installed = match action {
        "setup" | "install" => {
            fs::create_dir_all(path.parent().expect("skill path has a parent")).with_context(
                || format!("failed to create skill directory for {}", path.display()),
            )?;
            fs::write(&path, GHOSTDECK_A2A_SKILL)
                .with_context(|| format!("failed to install {}", path.display()))?;
            true
        }
        "uninstall" => {
            if fs::read_to_string(&path).ok().as_deref() == Some(GHOSTDECK_A2A_SKILL) {
                fs::remove_file(&path)
                    .with_context(|| format!("failed to remove {}", path.display()))?;
            }
            false
        }
        _ => bail!("Usage: ghostdeck skill setup [codex]|uninstall [codex]"),
    };
    let action = if installed {
        "installed"
    } else {
        "uninstalled"
    };
    if json_output {
        Ok(CommandOutput::Json(
            json!({"action": action, "skills": ["codex"]}),
        ))
    } else {
        Ok(CommandOutput::Text(format!(
            "OK {action} skill: codex ({})",
            path.display()
        )))
    }
}

fn install_json_hooks(
    path: &Path,
    agent: agent_hooks::AgentKind,
    events: &[(&str, &str)],
) -> Result<()> {
    let mut root = read_json_object(path)?;
    let hooks = root
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks = hooks
        .as_object_mut()
        .ok_or_else(|| anyhow!("{} has non-object hooks field", path.display()))?;
    let marker = hook_marker(agent);
    for value in hooks.values_mut() {
        if let Some(entries) = value.as_array_mut() {
            entries.retain(|entry| !json_value_contains(entry, marker));
        }
    }
    hooks.retain(|_, value| {
        value
            .as_array()
            .map(|entries| !entries.is_empty())
            .unwrap_or(true)
    });

    for (agent_event, ghostdeck_event) in events {
        let entries = hooks
            .entry((*agent_event).to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let entries = entries
            .as_array_mut()
            .ok_or_else(|| anyhow!("{} hook {agent_event} is not an array", path.display()))?;
        entries.retain(|entry| !json_value_contains(entry, marker));
        let mut entry = json!({
            "hooks": [{
                "type": "command",
                "command": hook_command(agent, ghostdeck_event)?,
                "statusMessage": format!("GhostDeck {} session restore", agent.label()),
                "timeout": hook_timeout(agent)
            }]
        });
        if matches!(agent, agent_hooks::AgentKind::Claude) {
            entry["matcher"] = Value::String("*".to_string());
        }
        entries.push(entry);
    }

    write_json_object(path, &root)
}

fn hook_timeout(agent: agent_hooks::AgentKind) -> u64 {
    match agent {
        // Claude, Codex and agy take seconds; Gemini takes milliseconds.
        agent_hooks::AgentKind::Claude
        | agent_hooks::AgentKind::Codex
        | agent_hooks::AgentKind::Antigravity => 5,
        agent_hooks::AgentKind::Gemini => 5000,
        agent_hooks::AgentKind::OpenCode => 0,
    }
}

fn uninstall_json_hooks(path: &Path, agent: agent_hooks::AgentKind) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut root = read_json_object(path)?;
    if let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        let marker = hook_marker(agent);
        for value in hooks.values_mut() {
            if let Some(entries) = value.as_array_mut() {
                entries.retain(|entry| !json_value_contains(entry, marker));
            }
        }
        hooks.retain(|_, value| {
            value
                .as_array()
                .map(|entries| !entries.is_empty())
                .unwrap_or(true)
        });
    }
    write_json_object(path, &root)
}

fn install_opencode_plugin() -> Result<()> {
    let path = opencode_plugin_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(&path, opencode_plugin_source()?).context("failed to write OpenCode plugin")?;
    opencode_config_register_plugin(&path)
}

fn opencode_config_register_plugin(plugin_path: &Path) -> Result<()> {
    let config_path = opencode_config_path();
    let mut root = read_json_object(&config_path)?;
    let plugins = root
        .entry("plugin".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let plugins = plugins
        .as_array_mut()
        .ok_or_else(|| anyhow!("{} has non-array plugin field", config_path.display()))?;
    let plugin_str = plugin_path.to_string_lossy().into_owned();
    if !plugins.iter().any(|v| v.as_str() == Some(&plugin_str)) {
        plugins.push(Value::String(plugin_str));
    }
    write_json_object(&config_path, &root)
}

fn opencode_config_unregister_plugin() -> Result<()> {
    let config_path = opencode_config_path();
    if !config_path.exists() {
        return Ok(());
    }
    let plugin_path = opencode_plugin_path();
    let plugin_str = plugin_path.to_string_lossy().into_owned();
    let mut root = read_json_object(&config_path)?;
    if let Some(plugins) = root.get_mut("plugin").and_then(Value::as_array_mut) {
        plugins.retain(|v| v.as_str() != Some(&plugin_str));
    }
    write_json_object(&config_path, &root)
}

fn hook_command(agent: agent_hooks::AgentKind, event: &str) -> Result<String> {
    let disable_var = format!(
        "GHOSTDECK_{}_HOOKS_DISABLED",
        agent.store_name().to_ascii_uppercase()
    );
    let ghostdeck_command = hook_cli_command()?;
    let fallback = match agent {
        agent_hooks::AgentKind::Antigravity => "{}",
        _ => r#"{"continue":true,"suppressOutput":false}"#,
    };
    Ok(format!(
        "[ \"${{{disable_var}:-}}\" != \"1\" ] && {ghostdeck_command} --json hooks {} {} || echo '{fallback}'",
        agent.store_name(),
        event
    ))
}

fn hook_cli_command() -> Result<String> {
    let exe = env::current_exe().context("failed to resolve current executable")?;
    let file_name = exe
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if file_name == "ghostdeck-cli" {
        return Ok(shell_single_quote(&exe.to_string_lossy()));
    }
    Ok("ghostdeck".to_string())
}

fn opencode_plugin_cli_command() -> Result<String> {
    let exe = env::current_exe().context("failed to resolve current executable")?;
    let file_name = exe
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if file_name == "ghostdeck-cli" {
        return Ok(exe.to_string_lossy().to_string());
    }
    Ok("ghostdeck".to_string())
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn hook_marker(agent: agent_hooks::AgentKind) -> &'static str {
    match agent {
        agent_hooks::AgentKind::Claude => "hooks claude",
        agent_hooks::AgentKind::Codex => "hooks codex",
        agent_hooks::AgentKind::OpenCode => "hooks opencode",
        agent_hooks::AgentKind::Gemini => "hooks gemini",
        agent_hooks::AgentKind::Antigravity => "hooks agy",
    }
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("{} must contain a JSON object", path.display()))
}

fn write_json_object(path: &Path, object: &Map<String, Value>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let encoded = serde_json::to_vec_pretty(object).context("failed to encode hook config")?;
    fs::write(&temp, encoded).with_context(|| format!("failed to write {}", temp.display()))?;
    fs::rename(&temp, path).with_context(|| format!("failed to replace {}", path.display()))
}

fn json_value_contains(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(value) => value.contains(needle),
        Value::Array(values) => values
            .iter()
            .any(|value| json_value_contains(value, needle)),
        Value::Object(map) => map.values().any(|value| json_value_contains(value, needle)),
        _ => false,
    }
}

fn codex_hooks_path() -> PathBuf {
    env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
        .unwrap_or_else(|| PathBuf::from(".codex"))
        .join("hooks.json")
}

fn claude_settings_path() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
        .unwrap_or_else(|| PathBuf::from(".claude"))
        .join("settings.json")
}

fn gemini_settings_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".gemini/settings.json")
}

fn antigravity_hooks_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".gemini/config/hooks.json")
}

fn opencode_config_dir() -> PathBuf {
    env::var_os("OPENCODE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".config/opencode")))
        .unwrap_or_else(|| PathBuf::from(".config/opencode"))
}

fn opencode_plugin_path() -> PathBuf {
    opencode_config_dir().join("plugins/ghostdeck-session.js")
}

fn opencode_config_path() -> PathBuf {
    opencode_config_dir().join("config.json")
}

fn opencode_plugin_source() -> Result<String> {
    opencode_plugin_source_with_command(&opencode_plugin_cli_command()?)
}

fn opencode_plugin_source_with_command(ghostdeck_command: &str) -> Result<String> {
    let ghostdeck_command_json = serde_json::to_string(ghostdeck_command)
        .context("failed to encode OpenCode hook command")?;
    Ok(
        r#"// ghostdeck-opencode-session-plugin v2
// Installed by `ghostdeck hooks opencode install`. Do not edit manually.

import { spawnSync } from "node:child_process";
import { appendFileSync, mkdirSync } from "node:fs";
import { join } from "node:path";

const GHOSTDECK_COMMAND = __GHOSTDECK_COMMAND__;

function debug(outcome, details = {}) {
  if (process.env.GHOSTDECK_OPENCODE_HOOK_DEBUG !== "1" && outcome !== "spawn_failed") return;
  try {
    const dir = process.env.GHOSTDECK_AGENT_HOOK_STATE_DIR || (process.env.XDG_STATE_HOME ? join(process.env.XDG_STATE_HOME, "ghostdeck") : join(process.env.HOME || ".", ".local/state/ghostdeck"));
    mkdirSync(dir, { recursive: true });
    appendFileSync(join(dir, "opencode-plugin-debug.jsonl"), JSON.stringify({
      time: Date.now() / 1000,
      outcome,
      details
    }) + "\n");
  } catch (_) {}
}

function firstString(...values) {
  for (const value of values) {
    if (typeof value === "string" && value.trim().length > 0) return value.trim();
  }
  return null;
}

function props(event) {
  return (event && typeof event === "object" && event.properties) || {};
}

function data(event) {
  return (event && typeof event === "object" && event.data) || {};
}

function info(event) {
  const p = props(event);
  const d = data(event);
  return (p.info && typeof p.info === "object" && p.info) || (d.info && typeof d.info === "object" && d.info) || {};
}

function eventType(event) {
  const raw = firstString(event && event.type, event && event.name);
  if (!raw) return null;
  if (raw === "sync") return firstString(event && event.name);
  return raw.endsWith(".1") ? raw.slice(0, -2) : raw;
}

function sessionId(event) {
  const p = props(event);
  const d = data(event);
  const i = info(event);
  return firstString(p.sessionID, p.sessionId, p.session_id, d.sessionID, d.sessionId, d.session_id, i.id, event && event.sessionID, event && event.sessionId);
}

function cwd(ctx, event) {
  const p = props(event);
  const d = data(event);
  const i = info(event);
  return firstString(p.cwd, p.directory, d.cwd, d.directory, i.directory, i.path, ctx && ctx.directory, process.cwd());
}

function launchExecutable() {
  return firstString(process.env.GHOSTDECK_OPENCODE_EXECUTABLE, "opencode");
}

function send(kind, ctx, event) {
  if (process.env.GHOSTDECK_OPENCODE_HOOKS_DISABLED === "1") {
    debug("skip_disabled", { kind });
    return;
  }
  if (!process.env.GHOSTDECK_SURFACE_ID) {
    debug("skip_missing_surface", { kind, type: eventType(event), hasWorkspace: !!process.env.GHOSTDECK_WORKSPACE_ID });
    return;
  }
  const sid = sessionId(event);
  if (!sid) {
    debug("skip_missing_session", { kind, type: eventType(event), keys: Object.keys(event || {}) });
    return;
  }
  const type = eventType(event);
  const payload = {
    session_id: sid,
    cwd: cwd(ctx, event),
    hook_event_name: type,
    event: type
  };
  try {
    const command = process.env.GHOSTDECK_BIN || GHOSTDECK_COMMAND;
    const result = spawnSync(command, ["hooks", "opencode", kind], {
      input: JSON.stringify(payload),
      encoding: "utf8",
      stdio: ["pipe", "ignore", "ignore"],
      timeout: 5000,
      env: {
        ...process.env,
        GHOSTDECK_AGENT_LAUNCH_ARGV: launchExecutable(),
        GHOSTDECK_AGENT_LAUNCH_EXECUTABLE: launchExecutable(),
        GHOSTDECK_AGENT_LAUNCH_CWD: cwd(ctx, event)
      }
    });
    debug("spawned", { kind, type, status: result.status, error: result.error && String(result.error), command });
  } catch (error) {
    debug("spawn_failed", { kind, type, error: String(error) });
  }
}

const ghostdeckSessionRestore = async (ctx) => {
  debug("plugin_started", { directory: ctx && ctx.directory, hasSurface: !!process.env.GHOSTDECK_SURFACE_ID, hasWorkspace: !!process.env.GHOSTDECK_WORKSPACE_ID });
  return {
    event: async ({ event }) => {
    const type = eventType(event);
    debug("event", { type, rawType: event && event.type, rawName: event && event.name });
    if (!type) return;
    if (type === "session.created") send("session-start", ctx, event);
    if (type === "session.idle" || type === "session.updated" || type === "session.status" || type === "session.compacted") send("prompt-submit", ctx, event);
    if (type === "session.error") send("session-end", ctx, event);
    if (type === "session.deleted") send("cleanup", ctx, event);
    }
  };
};

export const GhostDeckSessionRestore = ghostdeckSessionRestore;
export default ghostdeckSessionRestore;
"#
        .replace("__GHOSTDECK_COMMAND__", &ghostdeck_command_json),
    )
}

async fn run_new_workspace(client: &mut Client, args: &[String]) -> Result<Value> {
    let cwd = parse_opt(args, "--cwd");
    let command = parse_opt(args, "--command");
    let original = resolve_current_workspace(client).await?;

    let mut params = Map::new();
    if let Some(cwd_value) = cwd.as_ref() {
        params.insert("cwd".to_string(), Value::String(cwd_value.clone()));
    }
    if let Some(command) = command.clone() {
        params.insert("command".to_string(), Value::String(command));
    }

    let created = client
        .call("workspace.create", Value::Object(params))
        .await
        .context("workspace.create failed")?;

    let _ = client
        .call("workspace.select", json!({ "workspace_id": original }))
        .await;

    Ok(created)
}

// ---------------------------------------------------------------------------
// `ghostdeck agent-team` — spin up a multi-agent collaboration workspace.
// ---------------------------------------------------------------------------
//
// Adds peer surfaces to the caller's tab, launches each agent's CLI, captures
// their surface IDs, and seeds an AGENTS.md in the shared cwd describing the
// XML-tagged message protocol and the peer directory so agents can message
// each other.
//
// The protocol (codified in AGENTS.md):
//   To send a message to a peer, run from any terminal:
//     ghostdeck send --surface <peer-surface-id> \\
//       $'<agent-msg from="<me>" to="<peer>" ts="<iso-8601>">\\n...\\n</agent-msg>\\n'
//
// Peers read their own terminals normally — the text appears at the prompt.
// Each agent should watch for <agent-msg from="..."> blocks and reply with
// the same envelope targeted back.

/// Built-in agent launcher commands. Chosen to match the CLIs the user
/// actually has installed (see README); the launch command is what gets
/// typed into the new workspace's terminal, so it also works as a fallback
/// shell command if the CLI isn't in PATH yet.
fn agent_launch_command(agent: &str) -> Option<(&'static str, String)> {
    match agent.to_lowercase().as_str() {
        "codex" => Some(("codex", "codex".to_string())),
        "claude" | "claude-code" => Some(("claude", "claude".to_string())),
        "opencode" => Some(("opencode", "opencode".to_string())),
        "gemini" | "gemini-cli" => Some(("gemini", "gemini".to_string())),
        "agy" | "antigravity" => Some(("agy", "agy".to_string())),
        _ => None,
    }
}

async fn run_agent_team(client: &mut Client, args: &[String]) -> Result<Value> {
    // Parse --agents codex,claude (default: codex,claude).
    let agents_raw = parse_opt(args, "--agents").unwrap_or_else(|| "codex,claude".to_string());
    let agents: Vec<String> = agents_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if agents.is_empty() {
        bail!("agent-team: --agents is empty");
    }

    let cwd = parse_opt(args, "--cwd")
        .or_else(|| {
            env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string())
        })
        .ok_or_else(|| anyhow!("agent-team: could not resolve --cwd"))?;

    // Optional: create peer surfaces without launching the CLIs.
    let no_launch = args.iter().any(|a| a == "--no-launch");
    let dry_run = args.iter().any(|a| a == "--dry-run");

    // Resolve the agent list up front so --dry-run can build a deterministic
    // peer table without touching the host.
    let resolved: Vec<(String, &'static str, String)> = agents
        .iter()
        .filter_map(|agent| {
            agent_launch_command(agent).map(|(name, launch)| (agent.clone(), name, launch))
        })
        .collect();
    for agent in &agents {
        if agent_launch_command(agent).is_none() {
            eprintln!("agent-team: unknown agent '{agent}', skipping");
        }
    }
    if resolved.is_empty() {
        bail!("agent-team: no valid agents spawned");
    }

    let agents_md_path = std::path::Path::new(&cwd).join("AGENTS.md");

    if dry_run {
        let peers: Vec<(String, String, String, String)> = resolved
            .iter()
            .map(|(_, name, launch)| {
                (
                    name.to_string(),
                    "<dry-run-pane>".to_string(),
                    format!("<dry-run-surface-{name}>"),
                    launch.clone(),
                )
            })
            .collect();
        let body = build_agents_md(
            &peers,
            &cwd,
            "<active-workspace>",
            "<dry-run-workspace>",
            "<dry-run-orchestrator>",
        );
        if let Err(err) = std::fs::write(&agents_md_path, body) {
            eprintln!(
                "agent-team: failed to write {}: {err}",
                agents_md_path.display()
            );
        }
        return Ok(json!({
            "ok": true,
            "cwd": cwd,
            "workspace_name": "<active-workspace>",
            "workspace_id": Value::Null,
            "orchestrator_surface_id": Value::Null,
            "agents_md": agents_md_path.to_string_lossy(),
            "dry_run": true,
            "no_launch": no_launch,
            "peers": peers
                .iter()
                .map(|(name, pane, surface, launch)| {
                    json!({
                        "agent": name,
                        "pane_id": pane,
                        "surface_id": surface,
                        "launch_command": launch,
                    })
                })
                .collect::<Vec<_>>(),
        }));
    }

    // 1. Resolve the orchestrator's workspace + pane. Prefer GHOSTDECK_* env (set
    //    in every ghostdeck-spawned terminal) and fall back to the host's active
    //    focus so callers from a regular shell still work.
    let orchestrator_workspace = env::var("GHOSTDECK_WORKSPACE_ID")
        .ok()
        .filter(|s| !s.is_empty());
    let orchestrator_surface_env = env::var("GHOSTDECK_SURFACE_ID")
        .ok()
        .filter(|s| !s.is_empty());
    let orchestrator_pane_env = env::var("GHOSTDECK_PANE_ID").ok().filter(|s| !s.is_empty());
    let orchestrator_tab_env = env::var("GHOSTDECK_TAB_ID").ok().filter(|s| !s.is_empty());

    let workspace_id = match orchestrator_workspace.clone() {
        Some(id) => id,
        None => resolve_current_workspace(client)
            .await
            .context("agent-team: could not resolve active workspace; run from inside a ghostdeck pane or pass --workspace")?,
    };

    // 2. Discover the orchestrator surface. If env didn't tell us,
    //    use the focused/first surface in the workspace.
    let surfaces = client
        .call(
            "surface.list",
            json!({ "workspace_id": workspace_id.clone() }),
        )
        .await
        .context("surface.list failed for active workspace")?;
    let surface_rows = surfaces
        .get("surfaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if surface_rows.is_empty() {
        bail!("agent-team: active workspace has no surfaces");
    }
    let orchestrator_surface = orchestrator_surface_env.clone().unwrap_or_else(|| {
        surface_rows
            .iter()
            .find(|row| row.get("focused").and_then(Value::as_bool) == Some(true))
            .and_then(|row| get_string(row, &["surface_id"]))
            .or_else(|| get_string(&surface_rows[0], &["surface_id"]))
            .unwrap_or_default()
    });
    if orchestrator_surface.is_empty() {
        bail!("agent-team: could not determine orchestrator surface");
    }
    let orchestrator_pane = orchestrator_pane_env.unwrap_or_else(|| {
        surface_rows
            .iter()
            .find(|row| {
                get_string(row, &["surface_id"]).as_deref() == Some(orchestrator_surface.as_str())
            })
            .and_then(|row| get_string(row, &["pane_id"]))
            .unwrap_or_default()
    });

    // 3. Workspace name (for AGENTS.md header) — best-effort lookup.
    let workspace_name = client
        .call("workspace.list", json!({}))
        .await
        .ok()
        .and_then(|v| v.get("workspaces").and_then(Value::as_array).cloned())
        .and_then(|rows| {
            rows.into_iter().find(|row| {
                get_string(row, &["workspace_id", "id"]).as_deref() == Some(workspace_id.as_str())
            })
        })
        .and_then(|row| get_string(&row, &["name", "title"]))
        .unwrap_or_else(|| "active workspace".to_string());

    // 4. Add peers to the orchestrator's tab. The host places them in columns.
    let tab_id = orchestrator_tab_env
        .or_else(|| {
            orchestrator_surface
                .split(':')
                .nth(1)
                .map(ToOwned::to_owned)
        })
        .ok_or_else(|| anyhow!("agent-team: could not determine orchestrator tab"))?;
    let cwd = fs::canonicalize(&cwd)
        .with_context(|| format!("agent-team: invalid working directory {cwd}"))?
        .to_string_lossy()
        .into_owned();
    let mut peers: Vec<(String, String, String, String)> = Vec::new();
    for (_alias, name, launch) in &resolved {
        let created = client
            .call(
                "surface.add",
                json!({
                    "workspace_id": workspace_id,
                    "tab_id": tab_id,
                    "source_surface_id": orchestrator_surface,
                    "cwd": cwd,
                    "command": (!no_launch).then_some(launch),
                }),
            )
            .await
            .with_context(|| format!("surface.add failed for agent '{name}'"))?;
        let surface_id = get_string(&created, &["surface_id"]).ok_or_else(|| {
            anyhow!("agent-team: surface.add for '{name}' returned no surface_id")
        })?;
        peers.push((
            name.to_string(),
            orchestrator_pane.clone(),
            surface_id,
            launch.clone(),
        ));
    }

    // 5. Write AGENTS.md into the shared cwd, clobbering any existing file.
    let body = build_agents_md(
        &peers,
        &cwd,
        &workspace_name,
        &workspace_id,
        &orchestrator_surface,
    );
    if let Err(err) = std::fs::write(&agents_md_path, body) {
        eprintln!(
            "agent-team: failed to write {}: {err}",
            agents_md_path.display()
        );
    }

    Ok(json!({
        "ok": true,
        "cwd": cwd,
        "workspace_name": workspace_name,
        "workspace_id": workspace_id,
        "orchestrator_pane_id": orchestrator_pane,
        "orchestrator_surface_id": orchestrator_surface,
        "agents_md": agents_md_path.to_string_lossy(),
        "dry_run": false,
        "no_launch": no_launch,
        "peers": peers
            .iter()
            .map(|(name, pane, surface, launch)| {
                json!({
                    "agent": name,
                    "pane_id": pane,
                    "surface_id": surface,
                    "launch_command": launch,
                })
            })
            .collect::<Vec<_>>(),
    }))
}

fn build_agents_md(
    peers: &[(String, String, String, String)],
    cwd: &str,
    workspace_name: &str,
    workspace_id: &str,
    orchestrator_surface: &str,
) -> String {
    let mut out = String::new();
    out.push_str("# AGENTS.md — agent-to-agent message protocol\n\n");
    out.push_str(
        "This file is auto-generated by `ghostdeck agent-team`. It defines how the\n\
         agents running in this workspace team communicate with each other via\n\
         the ghostdeck control socket. Humans should feel free to edit the\n\
         'Policies' section below; everything else is mechanical.\n\n",
    );

    out.push_str(&format!(
        "## Team workspace\n\n\
         The orchestrator and all spawned peers share one tab in a workspace:\n\n\
         - Workspace name: `{workspace_name}`\n\
         - Workspace ID: `{workspace_id}`\n\
         - Orchestrator surface: `{orchestrator_surface}`\n\
         - Shared cwd: `{cwd}`\n\n",
    ));

    out.push_str("## Peers in this team\n\n");
    out.push_str("| Agent | Pane | Surface | Launch command |\n");
    out.push_str("|-------|------|---------|----------------|\n");
    for (name, pane_id, surface_id, launch) in peers {
        out.push_str(&format!(
            "| `{name}` | `{pane_id}` | `{surface_id}` | `{launch}` |\n"
        ));
    }
    out.push('\n');
    out.push_str(
        "The orchestrator is not in the table — message it back using its\n\
         `Orchestrator surface` from the block above.\n\n",
    );

    out.push_str("## How to send a message\n\n");
    out.push_str(
        "Messages use the `<agent-msg>` XML envelope so they're easy to\n\
         extract from the terminal scrollback. To send a message to a peer,\n\
         look up their `Surface` in the peers table above and run (from any\n\
         shell, including the agent's own terminal — `ghostdeck` is on PATH):\n\n",
    );
    out.push_str("```bash\n");
    out.push_str("ghostdeck send --surface <peer-surface-id> $'<agent-msg from=\"<me>\" to=\"<peer>\" id=\"<uuid>\" ts=\"<iso8601>\">\\n<body/>\\n</agent-msg>\\n'\n");
    out.push_str("```\n\n");
    out.push_str(
        "The message appears at the peer's prompt as plain stdin, so the\n\
         peer's agent CLI picks it up like a normal user message. Trailing\n\
         newline is required so the agent's read-line actually fires.\n\n",
    );

    out.push_str("### Envelope format\n\n");
    out.push_str("```xml\n");
    out.push_str("<agent-msg from=\"codex\" to=\"claude\" id=\"<uuid>\" ts=\"2026-04-19T16:48:00Z\" reply-to=\"<parent-uuid>\">\n");
    out.push_str(
        "  <context>optional: one or two sentences about what the request is for</context>\n",
    );
    out.push_str("  <request>the actual ask, in prose or code</request>\n");
    out.push_str("  <expect>how you want the peer to reply (\"inline code diff\" / \"short summary\" / etc.)</expect>\n");
    out.push_str("</agent-msg>\n");
    out.push_str("```\n\n");

    out.push_str("Rules:\n");
    out.push_str("- `from` / `to` MUST be one of the agent names in the peers table.\n");
    out.push_str("- `id` is a fresh UUID (e.g. `uuidgen`); peers echo it in `reply-to`.\n");
    out.push_str("- `ts` is ISO-8601 UTC (`date -u +%Y-%m-%dT%H:%M:%SZ`).\n");
    out.push_str("- Inner tags are guidance, not required — `<request>` alone is fine.\n");
    out.push_str("- Keep bodies short; link to files in the shared cwd for anything long.\n\n");

    out.push_str("### Replying\n\n");
    out.push_str("Reply with the envelope reversed and `reply-to` set to the original `id`:\n\n");
    out.push_str("```bash\n");
    out.push_str("ghostdeck send --surface <orig-sender-surface-id> $'<agent-msg from=\"claude\" to=\"codex\" id=\"<new-uuid>\" reply-to=\"<orig-uuid>\" ts=\"<iso8601>\">\\n<response>...</response>\\n</agent-msg>\\n'\n");
    out.push_str("```\n\n");

    out.push_str("## Pinging the human\n\n");
    out.push_str(
        "When you need human input, use `ghostdeck notify` — it pops a toast\n\
         and lights up the workspace in the sidebar. Example:\n\n",
    );
    out.push_str("```bash\n");
    out.push_str("ghostdeck notify --subtitle 'needs review' --body 'Claude blocked on auth choice' 'Input needed'\n");
    out.push_str("```\n\n");

    out.push_str("## Environment contract\n\n");
    out.push_str(
        "Every pane spawned by ghostdeck inherits:\n\
         - `GHOSTDECK_WORKSPACE_ID` — the team workspace's UUID\n\
         - `GHOSTDECK_SURFACE_ID` — this pane's surface id (this is your `from`)\n\
         - `GHOSTDECK_PANE_ID`, `GHOSTDECK_TAB_ID`\n\
         - `GHOSTDECK_SOCKET` — the control socket path\n\n\
         This means `ghostdeck identify`, `ghostdeck send` (with `--surface`), and\n\
         `ghostdeck notify` all auto-target the right thing with no flags needed\n\
         from inside the agent's own terminal.\n\n",
    );

    out.push_str("## Adding a visible process surface\n\n");
    out.push_str(
        "Add a terminal surface to your own tab when a process should remain\n\
         visible to the human:\n\n",
    );
    out.push_str("```bash\n");
    out.push_str("ghostdeck add-surface --cwd apps/web --cmd 'npm run dev'\n");
    out.push_str("```\n\n");
    out.push_str(
        "GhostDeck starts your agent surface in the first column and arranges\n\
         added surfaces in columns of up to three. Relative --cwd paths use your\n\
         current directory; --cmd is sent to the terminal's configured shell.\n\n",
    );
    out.push_str(
        "Run another foreground command in an added surface after its shell prompt returns:\n\n",
    );
    out.push_str("```bash\nghostdeck run --surface <surface-id> --cmd 'npm test'\n```\n\n");
    out.push_str(
        "Close a surface you created when finished; this shuts down its terminal session:\n\n",
    );
    out.push_str("```bash\nghostdeck close-surface --surface <surface-id>\n```\n\n");

    out.push_str("## Policies (edit these freely)\n\n");
    out.push_str(
        "- If a peer is silent for more than 60 seconds, re-send with `reply-to` = your last id.\n",
    );
    out.push_str(
        "- Never send more than 200 lines at once; write to a file and send the path instead.\n",
    );
    out.push_str("- If two agents disagree on an approach, both message the human via `ghostdeck notify` and stop.\n");
    out.push_str("- Before taking destructive actions (rm, git push, kubectl apply), ask the human via `ghostdeck notify`.\n\n");

    out.push_str("---\n");
    out.push_str(
        "_Generated by `ghostdeck agent-team`. Safe to edit the Policies\n\
         section; regenerating will overwrite everything above it._\n",
    );

    out
}

async fn run_close_workspace(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok())
        .ok_or_else(|| anyhow!("close-workspace requires --workspace <id|ref>"))?;
    client
        .call("workspace.close", json!({ "workspace_id": workspace }))
        .await
}

async fn run_sidebar_state(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok())
        .ok_or_else(|| anyhow!("sidebar-state requires --workspace <id|ref>"))?;

    let listed = client.call("workspace.list", json!({})).await?;
    let rows = listed
        .get("workspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let matched = rows.into_iter().find(|row| {
        let id = get_string(row, &["workspace_id", "id"]).unwrap_or_default();
        let rf = get_string(row, &["workspace_ref", "ref"]).unwrap_or_default();
        workspace == id || workspace == rf
    });

    let cwd = matched
        .as_ref()
        .and_then(|row| get_string(row, &["cwd"]))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".to_string());

    let git_branch = if cwd != "none" {
        let output = Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .arg("rev-parse")
            .arg("--abbrev-ref")
            .arg("HEAD")
            .output();
        match output {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
            _ => "none".to_string(),
        }
    } else {
        "none".to_string()
    };

    Ok(json!({
        "workspace": workspace,
        "cwd": cwd,
        "git_branch": git_branch,
    }))
}

async fn run_new_surface(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace");
    call_in_workspace_scope(client, workspace, "surface.create", json!({})).await
}

async fn run_add_surface(client: &mut Client, args: &[String]) -> Result<Value> {
    if args == ["--help"] {
        return Ok(json!({
            "help": "Usage: ghostdeck add-surface [--cwd <directory>] [--cmd <shell-command>]\nAdds a terminal surface to the calling agent's tab. Relative --cwd paths resolve from the CLI's current directory. --cmd is sent verbatim to the terminal's configured shell."
        }));
    }
    let mut cwd = None;
    let mut command = None;
    let (pairs, rest) = args.as_chunks::<2>();
    for [flag, value] in pairs {
        match flag.as_str() {
            "--cwd" if cwd.is_none() => {
                let path = fs::canonicalize(value)
                    .with_context(|| format!("invalid working directory: {}", value))?;
                if !path.is_dir() {
                    bail!("working directory is not a directory: {}", path.display());
                }
                cwd = Some(
                    path.to_str()
                        .ok_or_else(|| anyhow!("working directory is not UTF-8"))?
                        .to_string(),
                );
            }
            "--cmd" if command.is_none() && !value.trim().is_empty() => {
                command = Some(value.clone());
            }
            _ => bail!("Usage: ghostdeck add-surface [--cwd <directory>] [--cmd <shell-command>]"),
        }
    }
    if !rest.is_empty() {
        bail!("Usage: ghostdeck add-surface [--cwd <directory>] [--cmd <shell-command>]");
    }
    let (workspace_id, tab_id, source_surface_id) = caller_terminal_identity()?;

    client
        .call(
            "surface.add",
            json!({
                "workspace_id": workspace_id,
                "tab_id": tab_id,
                "source_surface_id": source_surface_id,
                "cwd": cwd,
                "command": command,
            }),
        )
        .await
}

fn caller_terminal_identity() -> Result<(String, String, String)> {
    let read = |name| {
        nonempty(env::var(name).ok()).ok_or_else(|| {
        anyhow!("agent surface commands require GHOSTDECK_WORKSPACE_ID, GHOSTDECK_TAB_ID and GHOSTDECK_SURFACE_ID")
    })
    };
    Ok((
        read("GHOSTDECK_WORKSPACE_ID")?,
        read("GHOSTDECK_TAB_ID")?,
        read("GHOSTDECK_SURFACE_ID")?,
    ))
}

async fn run_surface_action(client: &mut Client, action: &str, args: &[String]) -> Result<Value> {
    if args == ["--help"] {
        return Ok(
            json!({"help": "Usage: ghostdeck run --surface <id> --cmd <shell-command> | ghostdeck close-surface --surface <id>\nBoth commands are scoped to a surface created by you in your current tab. --cmd is sent verbatim to its configured shell."}),
        );
    }
    let (surface_id, command) = match action {
        "run" => match args {
            [flag, surface, cmd_flag, command]
                if flag == "--surface"
                    && !surface.trim().is_empty()
                    && cmd_flag == "--cmd"
                    && !command.trim().is_empty() =>
            {
                (surface.clone(), Some(command.clone()))
            }
            _ => bail!("run requires `--surface <id> --cmd <shell-command>`"),
        },
        "close-surface" => match args {
            [flag, surface] if flag == "--surface" && !surface.trim().is_empty() => {
                (surface.clone(), None)
            }
            _ => bail!("close-surface requires `--surface <id>`"),
        },
        _ => bail!("unknown surface action: {action}"),
    };
    let (workspace_id, tab_id, source_surface_id) = caller_terminal_identity()?;
    let mut params = json!({
        "workspace_id": workspace_id,
        "tab_id": tab_id,
        "source_surface_id": source_surface_id,
        "surface_id": surface_id,
    });
    if let Some(command) = command {
        params["command"] = json!(command);
    }
    client
        .call(
            if action == "run" {
                "surface.run"
            } else {
                "surface.close"
            },
            params,
        )
        .await
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

async fn run_read_screen(client: &mut Client, args: &[String]) -> Result<Value> {
    if let Some(lines) = parse_opt(args, "--lines") {
        if lines.parse::<u64>().unwrap_or(0) == 0 {
            bail!("--lines must be greater than 0");
        }
    }

    let workspace = parse_opt(args, "--workspace");
    let surface = parse_opt(args, "--surface");
    let mut params = Map::new();
    if let Some(workspace) = workspace {
        params.insert("workspace_id".to_string(), Value::String(workspace));
    }
    if let Some(surface) = surface {
        params.insert("surface_id".to_string(), Value::String(surface));
    }

    client
        .call("surface.read_text", Value::Object(params))
        .await
}

async fn run_rename_workspace_like(
    client: &mut Client,
    command: &str,
    args: &[String],
) -> Result<Value> {
    let workspace =
        parse_opt(args, "--workspace").or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok());
    let title = trailing_title(args).ok_or_else(|| {
        if command == "rename-window" {
            anyhow!("rename-window requires a title")
        } else {
            anyhow!("rename-workspace requires a title")
        }
    })?;

    let mut params = Map::new();
    params.insert("title".to_string(), Value::String(title));
    if let Some(workspace) = workspace {
        params.insert("workspace_id".to_string(), Value::String(workspace));
    }

    client.call("workspace.rename", Value::Object(params)).await
}

async fn run_rename_tab(client: &mut Client, args: &[String]) -> Result<Value> {
    let workspace = parse_opt(args, "--workspace")
        .or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok())
        .unwrap_or_default();
    let tab = parse_opt(args, "--tab")
        .or_else(|| env::var("GHOSTDECK_TAB_ID").ok())
        .unwrap_or_default();
    let title = trailing_title(args).ok_or_else(|| anyhow!("rename-tab requires a title"))?;

    let mut params = Map::new();
    params.insert("action".to_string(), Value::String("rename".to_string()));
    params.insert("title".to_string(), Value::String(title));
    if !workspace.is_empty() {
        params.insert("workspace_id".to_string(), Value::String(workspace));
    }
    if !tab.is_empty() {
        params.insert("surface_id".to_string(), Value::String(tab));
    }

    client.call("tab.action", Value::Object(params)).await
}

async fn run_tab_action(client: &mut Client, args: &[String]) -> Result<Value> {
    if parse_flag(args, "--help") {
        return Ok(json!({
            "help": "Usage: ghostdeck tab-action --action <name> [--workspace <id|ref>] [--tab <id|ref>] [--title <text>]\nTarget tab:\n  --tab tab:<n>       Stable tab reference alias\n  --tab surface:<n>   Surface alias (legacy-compatible)\nExamples:\n  ghostdeck tab-action --workspace workspace:2 --tab tab:1 --action pin\n  ghostdeck tab-action --tab tab:3 --action mark-unread"
        }));
    }

    let action = parse_opt(args, "--action")
        .ok_or_else(|| anyhow!("tab-action requires --action <name>"))?;
    let workspace =
        parse_opt(args, "--workspace").or_else(|| env::var("GHOSTDECK_WORKSPACE_ID").ok());
    let tab = parse_opt(args, "--tab").or_else(|| env::var("GHOSTDECK_TAB_ID").ok());
    let title = parse_opt(args, "--title").or_else(|| trailing_title(args));

    let mut params = Map::new();
    params.insert("action".to_string(), Value::String(action.clone()));
    if let Some(workspace) = workspace {
        params.insert("workspace_id".to_string(), Value::String(workspace));
    }
    if let Some(tab) = tab.clone() {
        params.insert("surface_id".to_string(), Value::String(tab));
    }
    if let Some(title) = title {
        params.insert("title".to_string(), Value::String(title));
    }

    let mut payload = client.call("tab.action", Value::Object(params)).await?;
    if let Some(obj) = payload.as_object_mut() {
        if !obj.contains_key("tab_ref") {
            obj.insert(
                "tab_ref".to_string(),
                Value::String(tab.unwrap_or_else(|| "tab:1".to_string())),
            );
        }
        if action == "pin" {
            obj.insert("pinned".to_string(), Value::Bool(true));
        }
        if action == "unpin" {
            obj.insert("pinned".to_string(), Value::Bool(false));
        }
    }
    Ok(payload)
}

fn is_unsupported_tmux_cmd(cmd: &str) -> bool {
    matches!(cmd, "popup" | "bind-key" | "unbind-key" | "copy-mode")
}

async fn run_tmux_compat(client: &mut Client, command: &str, args: &[String]) -> Result<Value> {
    if is_unsupported_tmux_cmd(command) {
        bail!("not supported");
    }

    match command {
        "capture-pane" => run_read_screen(client, args).await,
        "pipe-pane" => {
            let capture = run_read_screen(client, args).await?;
            let text = get_string(&capture, &["text"]).unwrap_or_default();
            let shell_cmd = parse_opt(args, "--command")
                .ok_or_else(|| anyhow!("pipe-pane requires --command"))?;
            let mut child = Command::new("bash")
                .arg("-lc")
                .arg(shell_cmd)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn pipe-pane command")?;
            if let Some(stdin) = child.stdin.as_mut() {
                use std::io::Write;
                stdin
                    .write_all(text.as_bytes())
                    .context("failed to write pipe-pane stdin")?;
            }
            let status = child
                .wait()
                .context("failed waiting for pipe-pane command")?;
            if !status.success() {
                bail!("pipe-pane command failed");
            }
            Ok(json!({"ok": true}))
        }
        "wait-for" => {
            let signal = parse_flag(args, "-S") || parse_flag(args, "--signal");
            let name = trailing_title(args).ok_or_else(|| anyhow!("wait-for requires a name"))?;
            let timeout = parse_opt(args, "--timeout")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(5);
            let path = wait_signal_path(&name);
            if signal {
                fs::write(&path, b"1").context("failed to write wait-for signal")?;
                Ok(json!({"ok": true, "name": name}))
            } else {
                let deadline = Instant::now() + Duration::from_secs(timeout);
                loop {
                    if path.exists() {
                        let _ = fs::remove_file(&path);
                        return Ok(json!({"ok": true, "name": name}));
                    }
                    if Instant::now() >= deadline {
                        bail!("wait-for timed out waiting for '{}'", name);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        "find-window" => {
            let needle = trailing_title(args).unwrap_or_default();
            let listed = client.call("workspace.list", json!({})).await?;
            let rows = listed
                .get("workspaces")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut out = String::new();
            for row in rows {
                let title = get_string(&row, &["title", "name"]).unwrap_or_default();
                if title.contains(&needle) {
                    let handle = handle_from_payload(&row, "workspace_id", "workspace_ref");
                    out = format!("{} {}", handle, title);
                    break;
                }
            }
            Ok(json!({"text": out}))
        }
        "last-window" => client.call("workspace.last", json!({})).await,
        "next-window" => client.call("workspace.next", json!({})).await,
        "previous-window" => client.call("workspace.previous", json!({})).await,
        "clear-history" => {
            let workspace = parse_opt(args, "--workspace");
            let surface = parse_opt(args, "--surface");
            let mut p = Map::new();
            if let Some(surface) = surface {
                p.insert("surface_id".to_string(), Value::String(surface));
            }
            call_in_workspace_scope(client, workspace, "surface.clear_history", Value::Object(p))
                .await
        }
        "set-hook" => {
            let list_mode = parse_flag(args, "--list");
            let unset = parse_opt(args, "--unset");
            with_locked_json_map(&client.socket, "hooks", |hooks, path| {
                if list_mode {
                    let text = hooks
                        .iter()
                        .map(|(k, v)| format!("{}={}", k, v))
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Ok(json!({
                        "text": text,
                        "path": path.display().to_string(),
                    }));
                }
                if let Some(name) = unset {
                    hooks.remove(&name);
                    write_json_map(path, hooks)?;
                    return Ok(json!({"ok": true}));
                }
                let name = args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .cloned()
                    .unwrap_or_default();
                let body = trailing_title(args).unwrap_or_default();
                if name.is_empty() || body.is_empty() {
                    bail!("set-hook requires <name> <command>");
                }
                hooks.insert(name, body);
                write_json_map(path, hooks)?;
                Ok(json!({"ok": true}))
            })
        }
        "set-buffer" => {
            let name =
                parse_opt(args, "--name").ok_or_else(|| anyhow!("set-buffer requires --name"))?;
            let body = trailing_title(args).unwrap_or_default();
            with_locked_json_map(&client.socket, "buffers", |buffers, path| {
                buffers.insert(name, body);
                write_json_map(path, buffers)?;
                Ok(json!({"ok": true}))
            })
        }
        "list-buffers" => with_locked_json_map(&client.socket, "buffers", |buffers, _path| {
            let text = buffers.keys().cloned().collect::<Vec<_>>().join("\n");
            Ok(json!({"text": text}))
        }),
        "paste-buffer" => {
            let name =
                parse_opt(args, "--name").ok_or_else(|| anyhow!("paste-buffer requires --name"))?;
            let workspace = parse_opt(args, "--workspace");
            let surface = parse_opt(args, "--surface");
            let text = with_locked_json_map(&client.socket, "buffers", |buffers, _path| {
                Ok(buffers.get(&name).cloned().unwrap_or_default())
            })?;
            let mut p = Map::new();
            if let Some(surface) = surface {
                p.insert("surface_id".to_string(), Value::String(surface));
            }
            p.insert("text".to_string(), Value::String(text));
            call_in_workspace_scope(client, workspace, "surface.send_text", Value::Object(p)).await
        }
        "respawn-pane" => {
            let workspace = parse_opt(args, "--workspace");
            let surface = parse_opt(args, "--surface");
            let command = parse_opt(args, "--command").unwrap_or_default();
            let mut p = Map::new();
            if let Some(surface) = surface {
                p.insert("surface_id".to_string(), Value::String(surface));
            }
            p.insert("text".to_string(), Value::String(format!("{}\n", command)));
            call_in_workspace_scope(client, workspace, "surface.send_text", Value::Object(p)).await
        }
        "display-message" => {
            let msg = trailing_title(args).unwrap_or_default();
            Ok(json!({"text": msg}))
        }
        _ => bail!("unknown tmux command"),
    }
}

async fn execute_command(client: &mut Client, opts: &GlobalOptions) -> Result<CommandOutput> {
    if let Some(raw_request) = &opts.request {
        let request: V2Request =
            serde_json::from_str(raw_request).context("request must be a valid v2 JSON object")?;
        let mut payload = client.send_request(request).await?;
        apply_id_format(&mut payload, opts.id_format);
        return Ok(CommandOutput::Json(payload));
    }

    if opts.command_args.is_empty() {
        print_help();
        bail!("missing command");
    }

    let command = opts.command_args[0].as_str();
    let args = &opts.command_args[1..];
    let effective_id_format = opts.id_format;
    let mut out = match command {
        "identify" => CommandOutput::Json(run_identify(client, args).await?),
        "list-panels" | "list-panes" | "list-workspaces" | "surface-health" => {
            let payload = run_list(client, command, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text(render_list_text(command, &payload))
            }
        }
        "send" => {
            let payload = run_send(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                let handle = handle_from_payload(&payload, "surface_id", "surface_ref");
                CommandOutput::Text(format!("OK {}", handle.trim()))
            }
        }
        "send-key" => {
            let payload = run_send_key(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                let handle = handle_from_payload(&payload, "surface_id", "surface_ref");
                CommandOutput::Text(format!("OK {}", handle.trim()))
            }
        }
        "notify" => {
            let payload = run_notify(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        "claude-hook" | "opencode-hook" | "gemini-hook" => {
            let agent = match command {
                "claude-hook" => agent_hooks::AgentKind::Claude,
                "opencode-hook" => agent_hooks::AgentKind::OpenCode,
                "gemini-hook" => agent_hooks::AgentKind::Gemini,
                _ => unreachable!(),
            };
            let payload = run_agent_hook(client, agent, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        "hooks" => return run_hooks_command(client, args, opts.json_output).await,
        "skill" => return run_skill_command(args, opts.json_output),
        "new-workspace" => {
            let payload = run_new_workspace(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                let handle = handle_from_payload(&payload, "workspace_id", "workspace_ref");
                CommandOutput::Text(format!("OK {}", handle))
            }
        }
        "close-workspace" => {
            let payload = run_close_workspace(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        "agent-team" => {
            let payload = run_agent_team(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                let agents_md = payload
                    .get("agents_md")
                    .and_then(|v| v.as_str())
                    .unwrap_or("AGENTS.md");
                let workspace = payload
                    .get("workspace_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let peers = payload
                    .get("peers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| p.get("agent").and_then(|v| v.as_str()))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                CommandOutput::Text(format!(
                    "OK agent-team workspace={workspace} peers=[{peers}] agents_md={agents_md}"
                ))
            }
        }
        "sidebar-state" => {
            let payload = run_sidebar_state(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                let workspace =
                    get_string(&payload, &["workspace"]).unwrap_or_else(|| "none".to_string());
                let cwd = get_string(&payload, &["cwd"]).unwrap_or_else(|| "none".to_string());
                let git_branch =
                    get_string(&payload, &["git_branch"]).unwrap_or_else(|| "none".to_string());
                CommandOutput::Text(format!(
                    "workspace={}\ncwd={}\ngit_branch={}",
                    workspace, cwd, git_branch
                ))
            }
        }
        "new-surface" => {
            let payload = run_new_surface(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                let handle = handle_from_payload(&payload, "surface_id", "surface_ref");
                CommandOutput::Text(format!("OK {}", handle))
            }
        }
        "add-surface" => {
            let payload = run_add_surface(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else if let Some(help) = get_string(&payload, &["help"]) {
                CommandOutput::Text(help)
            } else {
                let handle = handle_from_payload(&payload, "surface_id", "surface_ref");
                CommandOutput::Text(format!("OK {}", handle))
            }
        }
        "run" | "close-surface" => {
            let payload = run_surface_action(client, command, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else if let Some(help) = get_string(&payload, &["help"]) {
                CommandOutput::Text(help)
            } else {
                let handle = handle_from_payload(&payload, "surface_id", "surface_ref");
                CommandOutput::Text(if command == "run" {
                    format!("OK command sent to {handle}")
                } else {
                    format!("OK closed {handle}")
                })
            }
        }
        "tab-action" => {
            let payload = run_tab_action(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else if let Some(help) = get_string(&payload, &["help"]) {
                CommandOutput::Text(help)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        "rename-workspace" | "rename-window" => {
            let payload = run_rename_workspace_like(client, command, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        "rename-tab" => {
            let payload = run_rename_tab(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        "read-screen" | "capture-pane" => {
            let payload = run_read_screen(client, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else {
                CommandOutput::Text(get_string(&payload, &["text"]).unwrap_or_default())
            }
        }
        "pipe-pane" | "wait-for" | "find-window" | "last-window" | "next-window"
        | "previous-window" | "clear-history" | "set-hook" | "set-buffer" | "list-buffers"
        | "paste-buffer" | "respawn-pane" | "display-message" | "popup" | "bind-key"
        | "unbind-key" | "copy-mode" => {
            let payload = run_tmux_compat(client, command, args).await?;
            if opts.json_output {
                CommandOutput::Json(payload)
            } else if let Some(text) = get_string(&payload, &["text"]) {
                CommandOutput::Text(text)
            } else {
                CommandOutput::Text("OK".to_string())
            }
        }
        _ => bail!("unknown command: {}", command),
    };

    if let CommandOutput::Json(ref mut payload) = out {
        apply_id_format(payload, effective_id_format);
    }

    Ok(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    let opts = parse_global_args()?;
    if should_launch_host(&opts) {
        return launch_host();
    }

    let socket = resolve_socket_path(opts.socket.clone(), opts.socket_mode);

    let mut client = Client::new(socket);
    let output = execute_command(&mut client, &opts).await;

    match output {
        Ok(CommandOutput::Text(text)) => {
            println!("{}", text);
            Ok(())
        }
        Ok(CommandOutput::Json(value)) => {
            if opts.pretty {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value)
                        .context("failed to pretty print response")?
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string(&value).context("failed to encode json output")?
                );
            }
            Ok(())
        }
        Err(err) => {
            eprintln!("{}", err);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod cli_arg_tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn default_opts(command_args: Vec<String>) -> GlobalOptions {
        GlobalOptions {
            socket: None,
            socket_mode: SocketMode::Runtime,
            json_output: false,
            id_format: IdFormat::Refs,
            request: None,
            pretty: false,
            command_args,
        }
    }

    #[test]
    fn no_args_launches_host_but_cli_flags_do_not() {
        assert!(should_launch_host(&default_opts(Vec::new())));

        let mut json_only = default_opts(Vec::new());
        json_only.json_output = true;
        assert!(!should_launch_host(&json_only));

        assert!(!should_launch_host(&default_opts(args(&[
            "list-workspaces"
        ]))));
    }

    #[test]
    fn host_binary_candidates_cover_installed_and_dev_layouts() {
        let installed = Path::new("/usr/bin/ghostdeck");
        let candidates = host_binary_candidates(installed);
        assert!(candidates.contains(&PathBuf::from("/usr/libexec/ghostdeck/ghostdeck-host")));
        assert!(!candidates.contains(&PathBuf::from("/usr/bin/ghostdeck")));

        let dev = Path::new("/repo/target/debug/ghostdeck-cli");
        let candidates = host_binary_candidates(dev);
        assert!(candidates.contains(&PathBuf::from("/repo/target/debug/ghostdeck")));
    }

    #[test]
    fn notify_positional_title_skips_option_values() {
        let args = args(&[
            "--subtitle",
            "needs review",
            "--body",
            "blocked",
            "Input needed",
        ]);

        assert_eq!(trailing_title(&args).as_deref(), Some("Input needed"));
    }

    #[test]
    fn hook_event_comes_from_json_after_option_values() {
        let args = args(&["--workspace", "codex"]);
        let payload = json!({ "hook_event_name": "Notification" });

        assert_eq!(parse_hook_event(&args, &payload), "Notification");
    }

    #[test]
    fn hook_event_prefers_explicit_event_flag() {
        let args = args(&["--workspace", "codex", "--event", "Stop"]);
        let payload = json!({ "hook_event_name": "Notification" });

        assert_eq!(parse_hook_event(&args, &payload), "Stop");
    }

    #[test]
    fn hook_event_accepts_positional_event_after_options() {
        let args = args(&["--workspace", "codex", "Stop"]);
        let payload = json!({ "hook_event_name": "Notification" });

        assert_eq!(parse_hook_event(&args, &payload), "Stop");
    }

    #[test]
    fn external_session_end_preserves_restorable_hook_session() {
        for reason in [
            json!({}),
            json!({ "reason": "other" }),
            json!({ "reason": "clear" }),
        ] {
            assert_eq!(
                agent_hook_persistence_action(
                    agent_hooks::AgentKind::Claude,
                    "session-end",
                    &reason
                ),
                AgentHookPersistenceAction::Preserve
            );
        }
        assert_eq!(
            agent_hook_persistence_action(agent_hooks::AgentKind::Claude, "SessionEnd", &json!({})),
            AgentHookPersistenceAction::Preserve
        );
    }

    #[test]
    fn deliberate_session_exit_marks_restorable_hook_session_exited() {
        for reason in ["prompt_input_exit", "logout"] {
            assert_eq!(
                agent_hook_persistence_action(
                    agent_hooks::AgentKind::Claude,
                    "session-end",
                    &json!({ "reason": reason })
                ),
                AgentHookPersistenceAction::MarkExited
            );
        }
        assert_eq!(
            agent_hook_persistence_action(
                agent_hooks::AgentKind::Codex,
                "SessionEnd",
                &json!({ "reason": "other" })
            ),
            AgentHookPersistenceAction::MarkExited
        );
    }

    #[test]
    fn hook_session_keeps_start_directory_when_agent_cds() {
        let dir = tempfile::tempdir().unwrap();
        let store = agent_hooks::AgentHookSessionStore::new_for_dir("claude", dir.path());
        let args = ["--workspace", "ws", "--surface", "1:tab:leaf-0"].map(String::from);
        let fire = |event: &str, cwd: &str, source: &str| {
            let payload = json!({ "session_id": "s", "cwd": cwd, "source": source });
            persist_agent_hook_session(
                agent_hooks::AgentKind::Claude,
                &store,
                &args,
                &payload,
                event,
            )
            .unwrap();
            store.lookup("s").unwrap().unwrap().cwd
        };
        let start = |cwd| fire("session-start", cwd, "startup");
        assert_eq!(start("/proj").as_deref(), Some("/proj"));
        assert_eq!(
            fire("prompt-submit", "/proj/src", "").as_deref(),
            Some("/proj")
        );
        assert_eq!(
            fire("session-start", "/proj/src", "compact").as_deref(),
            Some("/proj")
        );
        // A resume from elsewhere starts a new process there.
        assert_eq!(start("/other").as_deref(), Some("/other"));
    }

    #[test]
    fn starting_a_session_replaces_earlier_ones_on_its_surface() {
        let dir = tempfile::tempdir().unwrap();
        let store = agent_hooks::AgentHookSessionStore::new_for_dir("claude", dir.path());
        let args = ["--workspace", "ws", "--surface", "1:tab:leaf-0"].map(String::from);
        let start = |session: &str, pid: u32| {
            let payload = json!({ "session_id": session, "cwd": "/p", "pid": pid.to_string() });
            persist_agent_hook_session(
                agent_hooks::AgentKind::Claude,
                &store,
                &args,
                &payload,
                "session-start",
            )
            .unwrap();
        };
        let exists = |session| store.lookup(session).unwrap().is_some();
        let live = std::process::id();
        start("a", live);
        start("b", live); // /clear in the same process
        assert!(!exists("a") && exists("b"));
        start("nested", 1); // another live process
        assert!(exists("b") && exists("nested"));
        start("c", u32::MAX); // the others are alive in different processes
        assert!(exists("b") && exists("nested") && exists("c"));
        start("d", live); // c's agent is gone
        assert!(!exists("c") && exists("d"));
    }

    #[test]
    fn parallel_hooks_keep_every_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = agent_hooks::AgentHookSessionStore::new_for_dir("claude", dir.path());
        std::thread::scope(|scope| {
            for session in 0..16 {
                let store = &store;
                scope.spawn(move || {
                    let args = ["--workspace", "ws", "--surface"].map(String::from);
                    let args = [&args[..], &[format!("1:tab:leaf-{session}")]].concat();
                    let payload = json!({ "session_id": format!("s{session}"), "cwd": "/p" });
                    persist_agent_hook_session(
                        agent_hooks::AgentKind::Claude,
                        store,
                        &args,
                        &payload,
                        "stop",
                    )
                    .unwrap();
                });
            }
        });
        for session in 0..16 {
            assert!(store.lookup(&format!("s{session}")).unwrap().is_some());
        }
    }

    #[test]
    fn hook_session_tracks_whether_agent_is_idle() {
        let dir = tempfile::tempdir().unwrap();
        let store = agent_hooks::AgentHookSessionStore::new_for_dir("claude", dir.path());
        let args = ["--workspace", "ws", "--surface", "1:tab:leaf-0"].map(String::from);
        let fire = |event: &str, extra: Value| {
            let mut payload = json!({ "session_id": "s", "cwd": "/proj" });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            persist_agent_hook_session(
                agent_hooks::AgentKind::Claude,
                &store,
                &args,
                &payload,
                event,
            )
            .unwrap();
            store.lookup("s").unwrap().unwrap().idle
        };
        assert!(fire("session-start", json!({ "source": "startup" })));
        assert!(!fire("prompt-submit", json!({})));
        // Mid-turn events keep the session busy.
        assert!(!fire(
            "notification",
            json!({ "notification_type": "permission_prompt" })
        ));
        assert!(!fire("session-start", json!({ "source": "compact" })));
        assert!(fire("stop", json!({})));
        assert!(!fire("prompt-submit", json!({})));
        assert!(fire(
            "notification",
            json!({ "notification_type": "idle_prompt" })
        ));
    }

    #[test]
    fn internal_cleanup_removes_restorable_hook_session() {
        assert_eq!(
            agent_hook_persistence_action(agent_hooks::AgentKind::Claude, "cleanup", &json!({})),
            AgentHookPersistenceAction::Remove
        );
        assert_eq!(
            agent_hook_persistence_action(
                agent_hooks::AgentKind::Claude,
                "restore-exit",
                &json!({})
            ),
            AgentHookPersistenceAction::Remove
        );
    }

    #[test]
    fn default_hook_setup_omits_opencode_until_supported() {
        assert_eq!(
            default_hook_targets(),
            vec![
                agent_hooks::AgentKind::Codex,
                agent_hooks::AgentKind::Claude,
                agent_hooks::AgentKind::Gemini,
                agent_hooks::AgentKind::Antigravity,
            ]
        );
        assert!(!default_hook_targets().contains(&agent_hooks::AgentKind::OpenCode));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn daemon_run_hooks_find_the_agent_terminal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (proj, other) = (dir.path().join("proj"), dir.path().join("other"));
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&other).unwrap();
        let tag = format!("detached-{}", std::process::id());
        let spawn = |cwd: &Path, surface: &str, args: &str| {
            std::process::Command::new("bash")
                .args([
                    "-c",
                    &format!("exec -a codex bash -c 'sleep 30; true' codex {args}"),
                ])
                .current_dir(cwd)
                .env("GHOSTDECK_SURFACE_ID", format!("{tag}-{surface}"))
                .spawn()
                .expect("spawn")
        };
        let mut agents = [spawn(&proj, "a", ""), spawn(&other, "b", "")];
        std::thread::sleep(std::time::Duration::from_millis(100));
        let surface = |session: &str, cwd: &Path, taken: &[String]| {
            detached_agent_process(agent_hooks::AgentKind::Codex, session, cwd.to_str(), taken)
                .and_then(|(_, environ)| env_value_from_environ(&environ, "GHOSTDECK_SURFACE_ID"))
        };
        assert_eq!(surface("s1", &proj, &[]), Some(format!("{tag}-a")));
        assert_eq!(surface("s1", &dir.path().join("nowhere"), &[]), None);

        let mut more = [
            spawn(&proj, "c", ""),
            spawn(&proj, "d", &format!("resume {tag}")),
        ];
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(surface(&tag, &proj, &[]), Some(format!("{tag}-d")));
        assert_eq!(surface("s2", &proj, &[]), None);
        let taken = [format!("{tag}-a"), format!("{tag}-d")];
        assert_eq!(surface("s2", &proj, &taken), Some(format!("{tag}-c")));

        for agent in agents.iter_mut().chain(more.iter_mut()) {
            agent.kill().unwrap();
            agent.wait().unwrap();
        }
    }

    #[test]
    fn text_proto_string_unescapes_agy_titles() {
        let annotation = "title:\"Fix \\\"quotes\\\" \\303\\251t\\303\\251 \\\\ ok\"  last_user_view_time:{seconds:1}";
        assert_eq!(
            text_proto_string(annotation, "title").as_deref(),
            Some("Fix \"quotes\" été \\ ok")
        );
        assert_eq!(
            text_proto_string("title:\"\\0012\"", "title").as_deref(),
            Some("\u{1}2")
        );
        assert_eq!(text_proto_string("title:\"unterminated", "title"), None);
        assert_eq!(text_proto_string("subtitle:\"x\"", "title"), None);
    }

    #[test]
    fn antigravity_stop_reads_the_reply_from_its_transcript() {
        use agent_hooks::AgentKind::Antigravity;
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("transcript_full.jsonl");
        let steps = [
            json!({"type": "USER_INPUT", "content": "hi"}),
            json!({"type": "PLANNER_RESPONSE", "content": "All  done"}),
            json!({"type": "PLANNER_RESPONSE", "tool_calls": "[]"}),
        ];
        let lines: Vec<_> = steps.iter().map(Value::to_string).collect();
        fs::write(&transcript, lines.join("\n")).expect("write transcript");
        let stop =
            |reason| json!({"terminationReason": reason, "transcriptPath": transcript.to_str()});
        assert_eq!(
            agent_hook_notification(Antigravity, "stop", &stop("NO_TOOL_CALL")),
            Some(("Antigravity finished".to_string(), "All done".to_string()))
        );
        assert_eq!(
            agent_hook_notification(Antigravity, "stop", &stop("USER_CANCELED")),
            None
        );
    }

    #[test]
    fn hook_notifications_only_fire_for_turn_events_with_useful_text() {
        use agent_hooks::AgentKind::{Claude, Codex};
        let stop = json!({ "last_assistant_message": "Fixed  the\nbug" });
        assert_eq!(
            agent_hook_notification(Claude, "stop", &stop),
            Some(("Claude finished".to_string(), "Fixed the bug".to_string()))
        );
        let long = json!({ "last_assistant_message": "x".repeat(500) });
        let (_, body) = agent_hook_notification(Claude, "stop", &long).expect("notification");
        assert_eq!(body.len(), 200);
        assert_eq!(
            agent_hook_notification(
                Claude,
                "notification",
                &json!({ "message": "Claude needs your permission to use Bash" })
            ),
            Some((
                "Claude needs you".to_string(),
                "Claude needs your permission to use Bash".to_string()
            ))
        );
        let idle = json!({ "notification_type": "idle_prompt", "message": "waiting" });
        assert_eq!(agent_hook_notification(Claude, "notification", &idle), None);
        for event in ["session-start", "prompt-submit", "session-end", "cleanup"] {
            assert_eq!(agent_hook_notification(Claude, event, &json!({})), None);
        }
        assert_eq!(agent_hook_notification(Codex, "stop", &stop), None);
    }

    #[test]
    fn opencode_plugin_embeds_installer_cli_command() {
        let source =
            opencode_plugin_source_with_command("/tmp/ghostdeck-cli").expect("plugin source");

        assert!(source.contains("const GHOSTDECK_COMMAND = \"/tmp/ghostdeck-cli\";"));
        assert!(source.contains("process.env.GHOSTDECK_BIN || GHOSTDECK_COMMAND"));
        assert!(!source.contains("process.env.GHOSTDECK_BIN || \"ghostdeck\""));
    }

    #[test]
    fn opencode_plugin_removes_only_deleted_sessions() {
        let source =
            opencode_plugin_source_with_command("/tmp/ghostdeck-cli").expect("plugin source");

        assert!(
            source.contains("if (type === \"session.error\") send(\"session-end\", ctx, event);")
        );
        assert!(source.contains("if (type === \"session.deleted\") send(\"cleanup\", ctx, event);"));
        assert!(source.contains("type === \"session.status\""));
        assert!(source.contains("type === \"session.compacted\""));
    }

    #[test]
    fn stop_hook_output_matches_codex_schema_shape() {
        let output = agent_hook_output(
            agent_hooks::AgentKind::Codex,
            "stop",
            &json!({ "session_id": "session-a" }),
        );

        assert_eq!(
            output,
            json!({
                "continue": true,
                "suppressOutput": false
            })
        );
    }

    #[test]
    fn session_start_hook_output_uses_camel_case_specific_output() {
        let output = agent_hook_output(
            agent_hooks::AgentKind::Claude,
            "session-start",
            &json!({ "additionalContext": "GhostDeck session restore tracking active." }),
        );

        assert_eq!(
            output,
            json!({
                "continue": true,
                "suppressOutput": false,
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": "GhostDeck session restore tracking active."
                }
            })
        );
    }

    #[test]
    fn antigravity_hook_output_is_empty_protojson_object() {
        for event in ["session-start", "prompt-submit", "stop"] {
            assert_eq!(
                agent_hook_output(
                    agent_hooks::AgentKind::Antigravity,
                    event,
                    &json!({ "conversationId": "conv-1" }),
                ),
                json!({})
            );
        }
        let cmd = hook_command(agent_hooks::AgentKind::Antigravity, "stop").expect("hook command");
        assert!(cmd.ends_with("|| echo '{}'"), "got: {cmd}");
    }

    #[test]
    fn claude_hook_install_writes_required_matcher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");

        install_json_hooks(
            &path,
            agent_hooks::AgentKind::Claude,
            &[("SessionStart", "session-start")],
        )
        .expect("install hooks");

        let root: Value =
            serde_json::from_slice(&fs::read(&path).expect("read settings")).expect("json");
        let entry = &root["hooks"]["SessionStart"][0];
        assert_eq!(entry["matcher"], "*");
        assert_eq!(entry["hooks"][0]["timeout"], 5);
        assert!(entry["hooks"][0]["command"]
            .as_str()
            .expect("command")
            .contains("hooks claude session-start"));
    }

    #[test]
    fn codex_hook_install_keeps_codex_schema_without_matcher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("hooks.json");

        install_json_hooks(
            &path,
            agent_hooks::AgentKind::Codex,
            &[("SessionStart", "session-start")],
        )
        .expect("install hooks");

        let root: Value =
            serde_json::from_slice(&fs::read(&path).expect("read hooks")).expect("json");
        let entry = &root["hooks"]["SessionStart"][0];
        assert!(entry.get("matcher").is_none());
        assert_eq!(entry["hooks"][0]["timeout"], 5);
        assert!(entry["hooks"][0]["command"]
            .as_str()
            .expect("command")
            .contains("hooks codex session-start"));
    }

    #[test]
    fn environ_parser_reads_requested_ghostdeck_value() {
        let environ = b"PATH=/bin\0GHOSTDECK_WORKSPACE_ID=ws-1\0GHOSTDECK_SURFACE_ID=7:tab-a\0";

        assert_eq!(
            env_value_from_environ(environ, "GHOSTDECK_WORKSPACE_ID").as_deref(),
            Some("ws-1")
        );
        assert_eq!(
            env_value_from_environ(environ, "GHOSTDECK_SURFACE_ID").as_deref(),
            Some("7:tab-a")
        );
        assert_eq!(env_value_from_environ(environ, "GHOSTDECK_PANE_ID"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_parser_handles_process_names_with_spaces() {
        let stat = "1234 (claude hook sh) S 987 1 1 0 -1 4194560";

        assert_eq!(parse_proc_stat_parent_pid(stat), Some(987));
    }

    #[test]
    fn hook_session_id_falls_back_to_transcript_stem() {
        let payload = json!({
            "transcript_path": "/home/amwill/.claude/projects/-home-amwill-Applications-ghostdeck/268746f1-5a8f-471c-85db-dc50649c2f9c.jsonl"
        });

        assert_eq!(
            hook_session_id(&payload).as_deref(),
            Some("268746f1-5a8f-471c-85db-dc50649c2f9c")
        );
    }

    #[test]
    fn hook_session_id_prefers_explicit_session_id() {
        let payload = json!({
            "session_id": "explicit-session",
            "transcript_path": "/tmp/transcript-session.jsonl"
        });

        assert_eq!(
            hook_session_id(&payload).as_deref(),
            Some("explicit-session")
        );
    }
}

#[cfg(test)]
mod agent_team_tests {
    use super::*;

    #[test]
    fn agent_launch_known() {
        for agent in [
            "codex",
            "claude",
            "claude-code",
            "opencode",
            "gemini",
            "gemini-cli",
            "agy",
        ] {
            assert!(
                agent_launch_command(agent).is_some(),
                "expected '{agent}' to be a known agent"
            );
        }
    }

    #[test]
    fn agent_launch_unknown_returns_none() {
        assert!(agent_launch_command("nonsense-cli").is_none());
    }

    #[test]
    fn agents_md_contains_protocol_and_peers() {
        let peers = vec![
            (
                "codex".to_string(),
                "10".to_string(),
                "10:tab-a".to_string(),
                "codex".to_string(),
            ),
            (
                "claude".to_string(),
                "11".to_string(),
                "11:tab-a".to_string(),
                "claude".to_string(),
            ),
        ];
        let md = build_agents_md(
            &peers,
            "/tmp/team",
            "active-ws",
            "ws-uuid-123",
            "9:terminal-orch",
        );

        // Header & generation marker
        assert!(md.contains("AGENTS.md — agent-to-agent message protocol"));
        assert!(md.contains("Generated by `ghostdeck agent-team`"));

        // Team workspace block
        assert!(md.contains("Workspace name: `active-ws`"));
        assert!(md.contains("Workspace ID: `ws-uuid-123`"));
        assert!(md.contains("Orchestrator surface: `9:terminal-orch`"));
        assert!(md.contains("Shared cwd: `/tmp/team`"));

        // Peer table rows (Agent | Pane | Surface | Launch)
        assert!(md.contains("| `codex` | `10` | `10:tab-a` | `codex` |"));
        assert!(md.contains("| `claude` | `11` | `11:tab-a` | `claude` |"));

        // Protocol envelope spec uses --surface, not --workspace
        assert!(md.contains("<agent-msg from=\"codex\" to=\"claude\""));
        assert!(md.contains("ghostdeck send --surface"));
        assert!(!md.contains("ghostdeck send --workspace"));
        assert!(md.contains("reply-to"));

        // Notify + env contract
        assert!(md.contains("ghostdeck notify"));
        assert!(md.contains("GHOSTDECK_WORKSPACE_ID"));
        assert!(md.contains("GHOSTDECK_SURFACE_ID"));
    }
}
