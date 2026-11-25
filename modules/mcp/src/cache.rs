use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tiechui_plugin_api::serde_json::{self, json};
use tiechui_plugin_api::{McpServerConfig, McpServerDefinition};

pub(crate) const CACHE_VERSION: u32 = 1;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedServer {
    pub tools: Vec<rmcp::model::Tool>,
    pub resources: bool,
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

pub(crate) fn fingerprint(definition: &McpServerDefinition, cwd: &Path) -> String {
    let config = &definition.config;
    let resolved_cwd = config
        .cwd
        .as_ref()
        .map_or_else(|| cwd.to_path_buf(), |p| cwd.join(p));
    let env_vars: Vec<(&str, Option<String>)> = config
        .env_vars
        .iter()
        .map(|name| (name.as_str(), std::env::var(name).ok()))
        .collect();
    let payload = json!({
        "version": CACHE_VERSION,
        "name": definition.name,
        "command": config.command,
        "args": config.args,
        "cwd": resolved_cwd.to_string_lossy(),
        "env": config.env,
        "env_vars": env_vars,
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

pub(crate) fn save_entry(
    home: &Path,
    fingerprint: &str,
    tools: &[rmcp::model::Tool],
    resources: bool,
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
    let mut cache = load(home);
    cache.version = CACHE_VERSION;
    cache.servers.insert(
        fingerprint.to_owned(),
        CachedServer {
            tools: tools.to_vec(),
            resources,
        },
    );
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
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
    if temp.write_all(&bytes).is_err() || temp.as_file().sync_all().is_err() {
        return;
    }
    let _ = temp.persist(&target);
}
