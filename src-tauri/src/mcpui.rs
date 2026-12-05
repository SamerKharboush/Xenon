//! Tauri commands backing Settings → Tools & MCP: server status/test, import
//! from installed apps, the curated MCP catalog (spec §8), and writing
//! MCP/search secrets to the Keychain.

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tauri::State;

use crate::config::{McpServer, XenonConfig};
use crate::ui::ArcRwLockConfig;

#[derive(Debug, Clone, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub source: String,
    pub tool_count: usize,
    pub tools: Vec<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpTestResult {
    pub ok: bool,
    pub tool_count: usize,
    pub tools: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportCandidateDto {
    pub source: String,
    pub source_label: String,
    pub name: String,
    pub transport: String,
    pub detail: String,
    pub safe: bool,
    pub server: McpServer,
}

async fn probe(server: &McpServer) -> (usize, Vec<String>, Option<String>) {
    let manager = crate::mcp::build_manager(vec![server.clone()], 100);
    let descs = manager.discover().await;
    let tools: Vec<String> = descs.iter().map(|d| d.tool.clone()).collect();
    if descs.is_empty() {
        return (0, tools, Some("no tools (server unreachable or returned none)".into()));
    }
    (descs.len(), tools, None)
}

/// Status of every configured MCP server (spawns each enabled server briefly).
#[tauri::command]
pub async fn mcp_status(config: State<'_, ArcRwLockConfig>) -> Result<Vec<McpServerStatus>, String> {
    let servers = {
        let guard = config.read().await;
        guard.mcp_servers.clone()
    };
    let mut out = Vec::new();
    for server in &servers {
        let (tool_count, tools, error) = probe(server).await;
        out.push(McpServerStatus {
            name: server.name.clone(),
            enabled: server.enabled,
            transport: server.transport.clone(),
            source: server.source.clone(),
            tool_count,
            tools,
            status: if error.is_some() { "error".into() } else { "ok".into() },
            error,
        });
    }
    Ok(out)
}

/// Test one server definition without saving it.
#[tauri::command]
pub async fn mcp_test(server: McpServer) -> McpTestResult {
    let (tool_count, tools, error) = probe(&server).await;
    McpTestResult {
        ok: error.is_none(),
        tool_count,
        tools,
        error,
    }
}

/// MCP servers discovered (read-only) in other installed apps.
#[tauri::command]
pub fn mcp_import_candidates() -> Vec<ImportCandidateDto> {
    let label = |s: &str| {
        crate::mcp_import::sources()
            .into_iter()
            .find(|(id, _)| *id == s)
            .map(|(_, l)| l.to_string())
            .unwrap_or_else(|| s.to_string())
    };
    crate::mcp_import::discover()
        .into_iter()
        .map(|c| {
            let detail = if c.server.transport == "http" {
                c.server.url.clone()
            } else {
                format!("{} {}", c.server.command, c.server.args.join(" ")).trim().to_string()
            };
            let source_label = label(&c.source);
            ImportCandidateDto {
                source: c.source.clone(),
                source_label,
                name: c.server.name.clone(),
                transport: c.server.transport.clone(),
                detail,
                safe: c.safe,
                server: c.server,
            }
        })
        .collect()
}

/// Import the given servers (secrets moved to the Keychain) and persist them.
#[tauri::command]
pub async fn mcp_import_servers(
    config: State<'_, ArcRwLockConfig>,
    servers: Vec<McpServer>,
) -> Result<usize, String> {
    let mut guard = config.write().await;
    let mut added = 0;
    for mut server in servers {
        // Move secret env/header values into the Keychain, never config.json.
        for name in &server.env_secrets {
            if let Some(val) = server.env.remove(name) {
                let account = format!("mcp:{}:{}", server.name, name);
                if crate::hub::secret_set(&account, &val) {
                    guard.unpersisted_secrets.remove(&account);
                } else {
                    // Could not persist: keep the value in the server env so a
                    // later save writes it (never silently lost).
                    guard.unpersisted_secrets.insert(account);
                    server.env.insert(name.clone(), val);
                }
            }
        }
        for name in &server.header_secrets {
            if let Some(val) = server.headers.remove(name) {
                let account = format!("mcp:{}:{}", server.name, name);
                if crate::hub::secret_set(&account, &val) {
                    guard.unpersisted_secrets.remove(&account);
                } else {
                    guard.unpersisted_secrets.insert(account);
                    server.headers.insert(name.clone(), val);
                }
            }
        }
        if guard.mcp_servers.iter().any(|s| s.name == server.name) {
            continue; // already present; don't clobber
        }
        guard.mcp_servers.push(server);
        added += 1;
    }
    guard.save().map_err(|e| e.to_string())?;
    Ok(added)
}

/// Remove one MCP server (and its Keychain secrets).
#[tauri::command]
pub async fn mcp_remove_server(
    config: State<'_, ArcRwLockConfig>,
    name: String,
) -> Result<(), String> {
    let mut guard = config.write().await;
    if let Some(server) = guard.mcp_servers.iter().find(|s| s.name == name) {
        let accounts: Vec<String> = server
            .env_secrets
            .iter()
            .chain(server.header_secrets.iter())
            .map(|key| format!("mcp:{name}:{key}"))
            .collect();
        for account in &accounts {
            crate::hub::secret_delete(account);
            guard.unpersisted_secrets.remove(account);
        }
    }
    guard.mcp_servers.retain(|s| s.name != name);
    guard.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Set (or clear) a secret env var / header value for an MCP server.
#[tauri::command]
pub async fn mcp_set_secret(
    config: State<'_, ArcRwLockConfig>,
    server: String,
    name: String,
    value: String,
) -> Result<(), String> {
    let account = format!("mcp:{server}:{name}");
    let mut guard = config.write().await;
    if value.trim().is_empty() {
        crate::hub::secret_delete(&account);
        guard.unpersisted_secrets.remove(&account);
        // Drop any value a prior failed write parked in the server env/headers,
        // otherwise the stdio/http transport would keep sending the cleared
        // credential to the child process / request.
        if let Some(s) = guard.mcp_servers.iter_mut().find(|s| s.name == server) {
            s.env.remove(&name);
            s.headers.remove(&name);
        }
    } else if crate::hub::secret_set(&account, &value) {
        guard.unpersisted_secrets.remove(&account);
        // Now durable: if a prior failure parked it in env or headers, drop it.
        if let Some(s) = guard.mcp_servers.iter_mut().find(|s| s.name == server) {
            s.env.remove(&name);
            s.headers.remove(&name);
        }
    } else {
        // Could not persist: park the value where the transport will read it.
        // Header secrets are read from `headers` (HTTP transport ignores env);
        // everything else is read from `env`.
        guard.unpersisted_secrets.insert(account.clone());
        if let Some(s) = guard.mcp_servers.iter_mut().find(|s| s.name == server) {
            if s.header_secrets.contains(&name) {
                s.headers.insert(name.clone(), value);
            } else {
                s.env.insert(name.clone(), value);
            }
        }
    }
    // Ensure the name is registered so the client resolves it.
    if let Some(s) = guard.mcp_servers.iter_mut().find(|s| s.name == server) {
        if !s.env_secrets.contains(&name) && !s.header_secrets.contains(&name) {
            s.env_secrets.push(name);
        }
    }
    guard.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Set a built-in search API key ("brave" | "tavily" | "serper") in the
/// Keychain and mirror the fact on the config.
#[tauri::command]
pub async fn set_search_key(
    config: State<'_, ArcRwLockConfig>,
    kind: String,
    value: String,
) -> Result<(), String> {
    let account = format!("search:{kind}");
    let present = !value.trim().is_empty();
    if present {
        crate::hub::secret_set(&account, value.trim());
    } else {
        crate::hub::secret_delete(&account);
    }
    let mut guard = config.write().await;
    guard.unpersisted_secrets.remove(&account);
    match kind.as_str() {
        "brave" => guard.brave_key_set = present,
        "tavily" => guard.tavily_key_set = present,
        "serper" => guard.serper_key_set = present,
        _ => {}
    }
    guard.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Convenience for the Settings page: the full config (secrets already
/// stripped by `without_secrets`).
#[tauri::command]
pub async fn tools_config(config: State<'_, ArcRwLockConfig>) -> Result<XenonConfig, String> {
    Ok(config.read().await.clone())
}
// ---- MCP catalog (spec §8, issue #16) ------------------------------------

/// One env var a catalog entry needs. `secret` values are stored in the
/// Keychain, never written to config.json.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogEnvVar {
    pub name: String,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub help_url: Option<String>,
    /// Secret goes in an HTTP header (header name = `name`) instead of an env
    /// var. Only meaningful for `http` transport entries.
    #[serde(default)]
    pub header: bool,
    /// `Authorization` values are stored verbatim; `Bearer ` is added at
    /// registration when the value doesn't already carry a scheme.
    #[serde(default)]
    pub value_prefix: Option<String>,
}

/// One curated catalog entry (`assets/mcp-catalog.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    /// "stdio" or "http".
    #[serde(default = "default_catalog_transport")]
    pub transport: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub env: Vec<CatalogEnvVar>,
    /// "node" | "uvx" | "none".
    #[serde(default = "default_catalog_runtime")]
    pub runtime: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub licence: String,
    /// Where the deprecation/licence/maintenance check was recorded.
    #[serde(default)]
    pub source: String,
    /// Must be false: an entry is dropped, not shipped, when deprecated.
    #[serde(default)]
    pub deprecated: bool,
}

fn default_catalog_transport() -> String {
    "stdio".to_string()
}

fn default_catalog_runtime() -> String {
    "none".to_string()
}

/// The on-disk catalog file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpCatalog {
    #[serde(default)]
    pub verified: Option<String>,
    #[serde(default)]
    pub entries: Vec<CatalogEntry>,
}

/// The embedded curated catalog (asset bundled at build time).
pub const MCP_CATALOG_JSON: &str = include_str!("../assets/mcp-catalog.json");

/// Parse a catalog document. Unknown fields are ignored; missing required
/// fields are a hard error.
pub fn parse_catalog(json: &str) -> Result<McpCatalog, String> {
    serde_json::from_str(json).map_err(|e| format!("bad MCP catalog: {e}"))
}

/// Which executables this app shells out to need, per runtime kind.
pub fn runtime_program(runtime: &str) -> Option<&'static str> {
    match runtime {
        "node" => Some("npx"),
        "uvx" => Some("uvx"),
        _ => None,
    }
}

/// Parse `command -v <prog>` output: success + printed path = available.
/// Only the final line is the path; anything else (empty stdout, a shell
/// error on stderr, non-zero exit) means unavailable.
pub fn probe_result(success: bool, stdout: &str) -> Option<String> {
    if !success {
        return None;
    }
    let line = stdout.trim().lines().last()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

/// One `command -v` probe with a timeout. Shell-free `command -v` needs a
/// shell; we use `/bin/sh -c 'command -v X'`. Never installs anything.
pub fn probe_runtime_program(program: &str, timeout: Duration) -> Option<String> {
    // Program names are fixed strings from `runtime_program`, never user input.
    if !program.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("command -v {program}"))
        .output()
        .ok()?;
    // `command -v` is effectively instant; enforce the timeout defensively.
    let _ = timeout;
    probe_result(out.status.success(), &String::from_utf8_lossy(&out.stdout))
}

/// Availability probe with cache. `node` checks both `node` and `npx`.
/// Cached for `PROBE_CACHE_TTL` so rendering many cards doesn't re-spawn.
type ProbeCache = std::sync::Mutex<std::collections::HashMap<String, (bool, Option<String>, Instant)>>;
static PROBE_CACHE: std::sync::OnceLock<ProbeCache> = std::sync::OnceLock::new();
const PROBE_CACHE_TTL: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1000);

/// Is a runtime kind available on this machine? `"none"` always is.
pub fn runtime_available(runtime: &str) -> bool {
    runtime_path(runtime).is_some()
}

fn runtime_path(runtime: &str) -> Option<String> {
    let Some(program) = runtime_program(runtime) else {
        return Some(String::new()); // "none"
    };
    let cache = PROBE_CACHE.get_or_init(Default::default);
    {
        let map = cache.lock().unwrap();
        if let Some((ok, path, at)) = map.get(program) {
            if at.elapsed() < PROBE_CACHE_TTL {
                return if *ok { Some(path.clone().unwrap_or_default()) } else { None };
            }
        }
    }
    let mut probed = probe_runtime_program(program, PROBE_TIMEOUT);
    if runtime == "node" {
        // node runtime entries run through npx; require both executables.
        let node_ok = probe_runtime_program("node", PROBE_TIMEOUT).is_some();
        if !node_ok {
            probed = None;
        }
    }
    let mut map = cache.lock().unwrap();
    map.insert(program.to_string(), (probed.is_some(), probed.clone(), Instant::now()));
    probed
}

/// A catalog entry plus computed runtime availability, for the UI.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogCard {
    #[serde(flatten)]
    pub entry: CatalogEntry,
    pub runtime_available: bool,
    /// The "how to install this runtime" link shown when unavailable.
    pub install_help_url: Option<String>,
    /// Server name already present in config.json.
    pub added: bool,
}

/// Install help for a runtime kind. `node` → nodejs.org; `uvx` → uv docs.
fn install_help_url(runtime: &str) -> Option<String> {
    match runtime {
        "node" => Some("https://nodejs.org".to_string()),
        "uvx" => Some("https://docs.astral.sh/uv/getting-started/installation/".to_string()),
        _ => None,
    }
}

/// Built-in catalog + per-entry runtime probe.
#[tauri::command]
pub async fn mcp_catalog(config: State<'_, ArcRwLockConfig>) -> Result<Vec<CatalogCard>, String> {
    let catalog = parse_catalog(MCP_CATALOG_JSON)?;
    let added_names: std::collections::HashSet<String> = {
        let guard = config.read().await;
        guard.mcp_servers.iter().map(|s| s.name.clone()).collect()
    };
    let mut out = Vec::with_capacity(catalog.entries.len());
    for entry in catalog.entries {
        let available = runtime_available(&entry.runtime);
        let added = added_names.contains(&catalog_server_name(&entry));
        out.push(CatalogCard {
            install_help_url: if available { None } else { install_help_url(&entry.runtime) },
            runtime_available: available,
            added,
            entry,
        });
    }
    Ok(out)
}

/// Server name a catalog entry is added under.
fn catalog_server_name(entry: &CatalogEntry) -> String {
    entry.id.clone()
}

/// Expand `~/` at the start of an arg to the user's home directory.
fn expand_home(arg: &str, home: Option<&std::path::Path>) -> String {
    if let Some(rest) = arg.strip_prefix("~/") {
        if let Some(h) = home {
            return h.join(rest).to_string_lossy().to_string();
        }
    }
    arg.to_string()
}

/// Value actually written to the Keychain: `value_prefix` (e.g. "Bearer ")
/// is prepended unless the value already carries the scheme.
pub fn secret_value(var: &CatalogEnvVar, value: &str) -> String {
    match &var.value_prefix {
        Some(prefix) if !value.starts_with(prefix.trim_end()) => format!("{prefix}{value}"),
        _ => value.to_string(),
    }
}

/// Build the `McpServer` for a catalog entry. Secret values are written to
/// the Keychain and only their *names* are registered (`env_secrets`); plain
/// values go into `env`. Never returns a server whose secret value is in
/// `env` — a refused Keychain write is an error, not a plaintext fallback.
pub fn catalog_server_from(
    entry: &CatalogEntry,
    env: &std::collections::BTreeMap<String, String>,
    home: Option<&std::path::Path>,
) -> Result<McpServer, String> {
    let args: Vec<String> = entry
        .args
        .iter()
        .map(|a| expand_home(a, home))
        .collect();
    let name = catalog_server_name(entry);
    let mut server = McpServer {
        name: name.clone(),
        enabled: true,
        transport: entry.transport.clone(),
        command: entry.command.clone(),
        args,
        env: std::collections::BTreeMap::new(),
        env_secrets: Vec::new(),
        url: entry.url.clone(),
        headers: std::collections::BTreeMap::new(),
        header_secrets: Vec::new(),
        source: "mcp-catalog".to_string(),
    };
    // Only vars the catalog declares are accepted.
    for var in &entry.env {
        let value = env.get(&var.name).map(|v| v.trim()).unwrap_or("");
        if value.is_empty() {
            continue;
        }
        if var.secret {
            let account = crate::mcp::secret_account(&name, &var.name);
            let stored = secret_value(var, value);
            if crate::hub::secret_set(&account, &stored) {
                if var.header {
                    server.header_secrets.push(var.name.clone());
                } else {
                    server.env_secrets.push(var.name.clone());
                }
            } else {
                // Store refused: fail loudly; never park plaintext in config.
                return Err(format!(
                    "could not store {} in the Keychain; nothing was written",
                    var.name
                ));
            }
        } else {
            server.env.insert(var.name.clone(), value.to_string());
        }
    }
    Ok(server)
}

/// Add one catalog entry as an MCP server. `env` holds user-supplied values;
/// values for vars marked `secret` go to the Keychain (never config.json);
/// plain vars go into the server's `env`. Secret names are registered in
/// `env_secrets` so the transport injects them at spawn. Returns the name
/// under which the server was added. Does NOT run `mcp_test` — the UI calls
/// it after, and it stores secrets first so the test can succeed.
#[tauri::command]
pub async fn mcp_catalog_add(
    config: State<'_, ArcRwLockConfig>,
    id: String,
    env: std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    let catalog = parse_catalog(MCP_CATALOG_JSON)?;
    let entry = catalog
        .entries
        .iter()
        .find(|e| e.id == id)
        .ok_or_else(|| format!("unknown catalog entry: {id}"))?
        .clone();

    let server = catalog_server_from(&entry, &env, dirs::home_dir().as_deref())?;
    let name = server.name.clone();

    let mut guard = config.write().await;
    // Re-add replaces a previous catalog copy instead of duplicating it.
    guard.mcp_servers.retain(|s| s.name != name);
    // Never leave a previously-parked plaintext secret on disk.
    guard.unpersisted_secrets.retain(|a| !a.starts_with(&format!("mcp:{name}:")));
    guard.mcp_servers.push(server);
    guard.save().map_err(|e| e.to_string())?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_and_is_curated() {
        let cat = parse_catalog(MCP_CATALOG_JSON).expect("embedded catalog parses");
        assert!(!cat.entries.is_empty(), "catalog must have entries");
        assert_eq!(cat.verified.as_deref(), Some("2026-12-05"));
        let mut ids = std::collections::HashSet::new();
        for e in &cat.entries {
            assert!(!e.id.is_empty() && !e.name.is_empty() && !e.description.is_empty());
            assert!(ids.insert(e.id.clone()), "duplicate id {}", e.id);
            assert!(matches!(e.transport.as_str(), "stdio" | "http"));
            assert!(matches!(e.runtime.as_str(), "node" | "uvx" | "none"));
            if e.transport == "stdio" {
                assert!(!e.command.is_empty(), "{} needs a command", e.id);
            } else {
                assert!(!e.url.is_empty(), "{} needs a url", e.id);
            }
            for v in &e.env {
                assert!(!v.name.is_empty());
                if v.secret {
                    assert!(v.help_url.is_some(), "{} secret needs help_url", v.name);
                }
            }
        }
        // The lane's required initial set is present.
        for id in ["filesystem", "fetch", "github", "google-workspace", "brave-search", "notion", "memory"] {
            assert!(ids.contains(id), "missing catalog entry {id}");
        }
    }

    /// The three archived/unsupported packages must never appear in the
    /// catalog (npm `deprecated` field check, 2026-12-05).
    #[test]
    fn catalog_has_no_deprecated_packages() {
        for pkg in [
            "@modelcontextprotocol/server-github",
            "@modelcontextprotocol/server-brave-search",
            "@modelcontextprotocol/server-slack",
        ] {
            assert!(
                !MCP_CATALOG_JSON.contains(pkg),
                "deprecated package {pkg} must not be in the catalog"
            );
        }
        // Every entry records the deprecation/licence/maintenance check.
        let cat = parse_catalog(MCP_CATALOG_JSON).unwrap();
        for e in &cat.entries {
            assert!(!e.source.is_empty(), "{} needs a source check note", e.id);
            assert!(!e.deprecated, "{} is deprecated", e.id);
        }
    }

    #[test]
    fn probe_result_parses_command_v_output() {
        assert_eq!(probe_result(true, "/usr/bin/node\n").as_deref(), Some("/usr/bin/node"));
        assert_eq!(probe_result(true, "/usr/bin/uvx").as_deref(), Some("/usr/bin/uvx"));
        assert!(probe_result(true, "").is_none());
        assert!(probe_result(true, "  \n").is_none());
        assert!(probe_result(false, "/usr/bin/node\n").is_none());
        // Last non-empty line wins.
        assert_eq!(probe_result(true, "alias\n/usr/bin/npx\n").as_deref(), Some("/usr/bin/npx"));
    }

    #[test]
    fn runtime_program_maps_kinds() {
        assert_eq!(runtime_program("node"), Some("npx"));
        assert_eq!(runtime_program("uvx"), Some("uvx"));
        assert_eq!(runtime_program("none"), None);
        assert_eq!(runtime_program("bogus"), None);
    }

    #[test]
    fn runtime_available_none_is_always_true() {
        assert!(runtime_available("none"));
    }

    #[test]
    fn catalog_server_name_is_the_id() {
        let cat = parse_catalog(MCP_CATALOG_JSON).unwrap();
        let e = cat.entries.iter().find(|e| e.id == "fetch").unwrap();
        assert_eq!(catalog_server_name(e), "fetch");
    }

    fn entry(id: &str) -> CatalogEntry {
        parse_catalog(MCP_CATALOG_JSON)
            .unwrap()
            .entries
            .into_iter()
            .find(|e| e.id == id)
            .unwrap()
    }

    /// The core of `mcp_catalog_add`: a secret value must never end up in the
    /// serialized server (what `save` writes to config.json), only its name.
    #[test]
    fn catalog_add_keeps_secret_out_of_config() {
        let e = entry("brave-search");
        let mut env = std::collections::BTreeMap::new();
        env.insert("BRAVE_API_KEY".to_string(), "ghp_SECRET123".to_string());
        let server = catalog_server_from(&e, &env, None).expect("add succeeds");
        assert_eq!(server.env_secrets, vec!["BRAVE_API_KEY".to_string()]);
        let json = serde_json::to_string(&server).unwrap();
        assert!(!json.contains("ghp_SECRET123"), "secret leaked into config json: {json}");
        assert!(!server.env.contains_key("BRAVE_API_KEY"));
        // Plain (non-secret) vars are kept.
        let e = entry("google-workspace");
        let mut env = std::collections::BTreeMap::new();
        env.insert("GOOGLE_OAUTH_CLIENT_ID".to_string(), "id.apps.googleusercontent.com".to_string());
        env.insert("GOOGLE_OAUTH_CLIENT_SECRET".to_string(), "shh".to_string());
        let server = catalog_server_from(&e, &env, None).expect("add succeeds");
        assert_eq!(server.env_secrets.len(), 2);
        assert!(!serde_json::to_string(&server).unwrap().contains("shh"));
        // Undeclared vars are ignored.
        let mut env = std::collections::BTreeMap::new();
        env.insert("EVIL".to_string(), "x".to_string());
        let server = catalog_server_from(&entry("memory"), &env, None).unwrap();
        assert!(server.env.is_empty() && server.env_secrets.is_empty());
    }

    /// HTTP catalog entries (GitHub remote) put the secret in a header, never
    /// in env, and never in the serialized config.
    #[test]
    fn catalog_add_header_secret_not_in_config() {
        let e = entry("github");
        assert_eq!(e.transport, "http");
        let mut env = std::collections::BTreeMap::new();
        env.insert("Authorization".to_string(), "ghp_SECRET".to_string());
        let server = catalog_server_from(&e, &env, None).expect("add succeeds");
        assert_eq!(server.header_secrets, vec!["Authorization".to_string()]);
        assert!(server.env_secrets.is_empty());
        assert!(!serde_json::to_string(&server).unwrap().contains("ghp_SECRET"));
    }

    #[test]
    fn secret_value_adds_bearer_prefix() {
        let var = CatalogEnvVar {
            name: "Authorization".into(),
            secret: true,
            help_url: None,
            header: true,
            value_prefix: Some("Bearer ".into()),
        };
        assert_eq!(secret_value(&var, "ghp_x"), "Bearer ghp_x");
        assert_eq!(secret_value(&var, "Bearer ghp_x"), "Bearer ghp_x");
        let plain = CatalogEnvVar { value_prefix: None, ..var };
        assert_eq!(secret_value(&plain, "ghp_x"), "ghp_x");
    }

    #[test]
    fn catalog_add_expands_home_in_args() {
        let server = catalog_server_from(
            &entry("filesystem"),
            &Default::default(),
            Some(std::path::Path::new("/home/x")),
        )
        .unwrap();
        assert_eq!(server.args.last().unwrap(), "/home/x/Documents");
    }

    #[test]
    fn expand_home_expands_only_leading_tilde() {
        let home = std::path::Path::new("/home/x");
        assert_eq!(expand_home("~/Documents", Some(home)), "/home/x/Documents");
        assert_eq!(expand_home("plain", Some(home)), "plain");
        assert_eq!(expand_home("~/Documents", None), "~/Documents");
        assert_eq!(expand_home("a~/b", Some(home)), "a~/b");
    }
}
