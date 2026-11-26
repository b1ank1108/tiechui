use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiechui_plugin_api::serde_json::{self, json};
use tiechui_plugin_api::{McpOrigin, McpServerConfig, McpServerDefinition, NetworkConfig};

pub(crate) const CACHE_VERSION: u32 = 1;
pub(crate) const MAX_CACHED_SERVERS: usize = 64;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedServer {
    pub tools: Vec<rmcp::model::Tool>,
    pub resources: bool,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ToolCache {
    pub version: u32,
    #[serde(default)]
    pub servers: BTreeMap<String, CachedServer>,
}

impl Default for ToolCache {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            servers: BTreeMap::new(),
        }
    }
}

pub(crate) fn is_stdio(config: &McpServerConfig) -> bool {
    config.command.is_some() && config.url.is_none()
}

pub(crate) fn path(home: &Path) -> PathBuf {
    home.join("cache").join("mcp-tools.json")
}

fn lock_path(home: &Path) -> PathBuf {
    home.join("cache").join("mcp-tools.lock")
}

fn is_project_origin(origin: &McpOrigin) -> bool {
    matches!(
        origin,
        McpOrigin::Project(_) | McpOrigin::Plugin { project: true, .. }
    )
}

fn fingerprint_cwd(definition: &McpServerDefinition, cwd: &Path) -> Option<String> {
    if let Some(explicit) = &definition.config.cwd {
        return Some(cwd.join(explicit).to_string_lossy().into_owned());
    }
    is_project_origin(&definition.origin).then(|| cwd.to_string_lossy().into_owned())
}

pub(crate) fn fingerprint(
    definition: &McpServerDefinition,
    cwd: &Path,
    network: &NetworkConfig,
) -> String {
    let config = &definition.config;
    let resolved_cwd = fingerprint_cwd(definition, cwd);
    let env_vars: Vec<(&str, Option<String>)> = config
        .env_vars
        .iter()
        .map(|name| (name.as_str(), std::env::var(name).ok()))
        .collect();
    let path_env = config
        .env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok());
    let network_env = network.subprocess_env();
    let payload = json!({
        "version": CACHE_VERSION,
        "name": definition.name,
        "command": config.command,
        "args": config.args,
        "cwd": resolved_cwd,
        "env": config.env,
        "env_vars": env_vars,
        "path_env": path_env,
        "network_env": network_env,
        "enabled_tools": config.enabled_tools,
        "disabled_tools": config.disabled_tools,
    });
    let digest = Sha256::digest(payload.to_string().as_bytes());
    format!("{digest:x}")
}

pub(crate) fn load(home: &Path) -> ToolCache {
    let file = path(home);
    let Ok(meta) = fs::symlink_metadata(&file) else {
        return ToolCache::default();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return ToolCache::default();
    }
    let Ok(bytes) = fs::read(&file) else {
        return ToolCache::default();
    };
    match serde_json::from_slice::<ToolCache>(&bytes) {
        Ok(cache) if cache.version == CACHE_VERSION => cache,
        _ => ToolCache::default(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn open_lock_file(home: &Path) -> Option<File> {
    let path = lock_path(home);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .ok()?;
    }
    file.lock().ok()?;
    Some(file)
}

fn evict_excess(cache: &mut ToolCache, max_entries: usize) {
    while cache.servers.len() > max_entries {
        let Some(oldest) = cache
            .servers
            .iter()
            .min_by(|(ka, va), (kb, vb)| va.updated_at_ms.cmp(&vb.updated_at_ms).then(ka.cmp(kb)))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        cache.servers.remove(&oldest);
    }
}

fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) {
    let Ok(mut temp) = tempfile::NamedTempFile::new_in(dir) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if temp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .is_err()
        {
            return;
        }
    }
    if temp.write_all(bytes).is_err() || temp.as_file().sync_all().is_err() {
        return;
    }
    let _ = temp.persist(target);
}

pub(crate) fn save_entry(
    home: &Path,
    fingerprint: &str,
    tools: &[rmcp::model::Tool],
    resources: bool,
) {
    save_entry_with_limit(home, fingerprint, tools, resources, MAX_CACHED_SERVERS);
}

pub(crate) fn save_entry_with_limit(
    home: &Path,
    fingerprint: &str,
    tools: &[rmcp::model::Tool],
    resources: bool,
    max_entries: usize,
) {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let target = path(home);
    if fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return;
    }
    let Some(dir) = target.parent() else {
        return;
    };
    if tiechui_plugin_api::private::create_dir_all(dir).is_err() {
        return;
    }
    let Some(_file_lock) = open_lock_file(home) else {
        return;
    };
    let mut cache = load(home);
    cache.version = CACHE_VERSION;
    let stamp = cache
        .servers
        .values()
        .map(|s| s.updated_at_ms)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(now_ms());
    cache.servers.insert(
        fingerprint.to_owned(),
        CachedServer {
            tools: tools.to_vec(),
            resources,
            updated_at_ms: stamp,
        },
    );
    evict_excess(&mut cache, max_entries);
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        write_atomic(dir, &target, &bytes);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn sample_def(origin: McpOrigin) -> McpServerDefinition {
        McpServerDefinition {
            name: "demo".into(),
            config: McpServerConfig {
                command: Some("mcp-demo".into()),
                ..Default::default()
            },
            origin,
        }
    }

    #[test]
    fn fingerprint_reflects_path_network_and_project_vs_global_cwd() {
        let wt_a = Path::new("/tmp/wt-a");
        let wt_b = Path::new("/tmp/wt-b");
        let net_default = NetworkConfig::default();
        let net_proxy = NetworkConfig {
            proxy: Some("http://127.0.0.1:8888".into()),
            ..Default::default()
        };

        let global = sample_def(McpOrigin::User(PathBuf::from(
            "/home/u/.tiechui/config.toml",
        )));
        assert_eq!(
            fingerprint(&global, wt_a, &net_default),
            fingerprint(&global, wt_b, &net_default),
            "global MCP server without explicit cwd must reuse cache across worktrees"
        );
        assert_ne!(
            fingerprint(&global, wt_a, &net_default),
            fingerprint(&global, wt_a, &net_proxy),
            "network subprocess_env must affect fingerprint"
        );

        let mut with_path = global.clone();
        with_path
            .config
            .env
            .insert("PATH".into(), "/custom/bin".into());
        assert_ne!(
            fingerprint(&global, wt_a, &net_default),
            fingerprint(&with_path, wt_a, &net_default),
            "PATH must affect fingerprint"
        );

        let project = sample_def(McpOrigin::Project(PathBuf::from(
            "/tmp/wt-a/.agents/mcp.toml",
        )));
        assert_ne!(
            fingerprint(&project, wt_a, &net_default),
            fingerprint(&project, wt_b, &net_default),
            "project-scoped MCP server without explicit cwd must stay scoped to cwd"
        );
    }

    #[test]
    fn save_entry_caps_entries_and_serializes_concurrent_writers() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        for idx in 0..6 {
            save_entry_with_limit(&home, &format!("fp-{idx}"), &[], false, 3);
        }
        let capped = load(&home);
        assert_eq!(capped.servers.len(), 3);
        assert!(!capped.servers.contains_key("fp-0"));
        assert!(!capped.servers.contains_key("fp-1"));
        assert!(!capped.servers.contains_key("fp-2"));
        assert!(capped.servers.contains_key("fp-5"));

        let home2 = dir.path().join("concurrent-home");
        std::thread::scope(|scope| {
            for idx in 0..16 {
                let h = &home2;
                scope.spawn(move || {
                    save_entry_with_limit(h, &format!("par-{idx:02}"), &[], idx % 2 == 0, 64);
                });
            }
        });
        let merged = load(&home2);
        assert_eq!(merged.servers.len(), 16);
    }
}
