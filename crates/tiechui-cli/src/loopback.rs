//! Shared loopback credential, wire framing, and lease helpers for session-scoped
//! CLI commands (`chui bot session`, `chui task`) and their app-server hubs.

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tiechui_protocol::ThreadId;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 16 << 20;
const MAX_LOOPBACK_FRAME: u64 = 1 << 20;
pub(crate) const LOOPBACK_IO_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LoopbackResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn load_credential_file<T: DeserializeOwned>(
    env_var: &str,
    missing_hint: &str,
    label: &str,
) -> Result<T, String> {
    let raw = std::env::var(env_var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("{env_var} is not set; {missing_hint}"))?;
    let path = Path::new(&raw);
    verify_credential_file(path)?;
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| {
        format!(
            "{}: invalid {label} session credential: {e}",
            path.display()
        )
    })
}

pub(crate) fn verify_credential_file(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{}: expected a regular credential file",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "{}: insecure credential permissions (expected 0600)",
                path.display()
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_credential_common(
    version: u32,
    expected_version: u32,
    token: &str,
    endpoint: &str,
    label: &str,
) -> Result<(), String> {
    if version != expected_version || token.trim().is_empty() {
        return Err(format!("invalid or unsupported {label} session credential"));
    }
    let addr: SocketAddr = endpoint
        .parse()
        .map_err(|e| format!("invalid {label} loopback endpoint {endpoint}: {e}"))?;
    if !addr.ip().is_loopback() {
        return Err(format!("refusing non-loopback {label} endpoint {endpoint}"));
    }
    Ok(())
}

pub(crate) async fn call_loopback<Req: Serialize>(
    endpoint: &str,
    req: &Req,
    label: &str,
    request_label: &str,
) -> Result<Value, String> {
    let addr: SocketAddr = endpoint
        .parse()
        .map_err(|e| format!("invalid endpoint: {e}"))?;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| format!("timed out connecting to chui app-server {label} endpoint"))?
        .map_err(|e| format!("failed to connect to chui app-server {label} endpoint: {e}"))?;
    exchange_loopback(stream, req, label, request_label).await
}

async fn exchange_loopback<Req: Serialize>(
    stream: TcpStream,
    req: &Req,
    label: &str,
    request_label: &str,
) -> Result<Value, String> {
    let mut payload = serde_json::to_string(req).map_err(|e| e.to_string())?;
    payload.push('\n');
    tokio::time::timeout(REQUEST_TIMEOUT, async move {
        let (read_half, mut write_half) = stream.into_split();
        write_half
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        write_half.flush().await.map_err(|e| e.to_string())?;
        read_loopback_reply(read_half, label, request_label).await
    })
    .await
    .map_err(|_| format!("{request_label} request timed out"))?
}

async fn read_loopback_reply(
    read_half: tokio::net::tcp::OwnedReadHalf,
    label: &str,
    request_label: &str,
) -> Result<Value, String> {
    let mut reader = BufReader::new(read_half).take(MAX_RESPONSE_BYTES);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err(format!(
            "chui app-server closed {label} connection without replying"
        ));
    }
    let resp: LoopbackResponse =
        serde_json::from_str(&line).map_err(|e| format!("invalid {label} response: {e}"))?;
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| format!("{request_label} request rejected")));
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

pub(crate) fn write_stdout_line(text: &str) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}").map_err(|e| e.to_string())
}

pub(crate) trait LeaseOwner: Send + Sync + 'static {
    fn release_lease(&self, thread_id: &ThreadId, lease_id: u64) -> bool;
}

pub(crate) struct LeaseGuard<H: LeaseOwner> {
    hub: Weak<H>,
    thread_id: ThreadId,
    lease_id: u64,
    file_path: PathBuf,
    revoked: AtomicBool,
}

impl<H: LeaseOwner> LeaseGuard<H> {
    pub(crate) fn new(
        hub: Weak<H>,
        thread_id: ThreadId,
        lease_id: u64,
        file_path: PathBuf,
    ) -> Self {
        Self {
            hub,
            thread_id,
            lease_id,
            file_path,
            revoked: AtomicBool::new(false),
        }
    }

    pub(crate) fn revoke(&self) {
        if self.revoked.swap(true, Ordering::AcqRel) {
            return;
        }
        let should_delete = match self.hub.upgrade() {
            Some(hub) => hub.release_lease(&self.thread_id, self.lease_id),
            None => true,
        };
        if should_delete {
            remove_file_quietly(&self.file_path);
        }
    }
}

impl<H: LeaseOwner> Drop for LeaseGuard<H> {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// Releases `thread_id` when its active entry matches `lease_id`.
/// Returns `(removed, should_delete_file)`.
pub(crate) fn release_active_lease<T>(
    active: &Mutex<HashMap<ThreadId, T>>,
    thread_id: &ThreadId,
    lease_id: u64,
    get_lease_id: impl Fn(&T) -> u64,
) -> (bool, bool) {
    let mut map = lock(active);
    if map
        .get(thread_id)
        .is_some_and(|entry| get_lease_id(entry) == lease_id)
    {
        map.remove(thread_id);
        return (true, true);
    }
    (false, !map.contains_key(thread_id))
}

#[derive(Default)]
pub(crate) struct LoopbackServer {
    endpoint: Mutex<Option<SocketAddr>>,
    listener_task: Mutex<Option<JoinHandle<()>>>,
}

impl LoopbackServer {
    pub(crate) fn ensure_endpoint<H, Fut, F>(
        &self,
        hub: Weak<H>,
        label: &str,
        handle: F,
    ) -> Result<SocketAddr, String>
    where
        H: Send + Sync + 'static,
        F: Fn(Arc<H>, TcpStream) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut guard = lock(&self.endpoint);
        if let Some(addr) = *guard {
            return Ok(addr);
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|e| format!("missing tokio runtime for {label} endpoint: {e}"))?;
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("bind {label} loopback listener: {e}"))?;
        std_listener
            .set_nonblocking(true)
            .map_err(|e| format!("configure {label} loopback listener: {e}"))?;
        let addr = std_listener
            .local_addr()
            .map_err(|e| format!("{label} loopback local_addr: {e}"))?;
        let _enter = runtime.enter();
        let listener = TcpListener::from_std(std_listener)
            .map_err(|e| format!("adopt {label} loopback listener: {e}"))?;
        let task = runtime.spawn(accept_loop(hub, listener, handle));
        *lock(&self.listener_task) = Some(task);
        *guard = Some(addr);
        Ok(addr)
    }

    pub(crate) fn shutdown(&self) {
        if let Some(task) = lock(&self.listener_task).take() {
            task.abort();
        }
        *lock(&self.endpoint) = None;
    }
}

async fn accept_loop<H, Fut, F>(hub: Weak<H>, listener: TcpListener, handle: F)
where
    H: Send + Sync + 'static,
    F: Fn(Arc<H>, TcpStream) -> Fut + Send + Sync + Clone + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        };
        let Some(strong) = hub.upgrade() else {
            break;
        };
        tokio::spawn(handle(strong, stream));
    }
}

pub(crate) async fn write_loopback_response(
    stream: &mut TcpStream,
    outcome: Result<Value, String>,
) {
    let response = match outcome {
        Ok(result) => LoopbackResponse {
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(error) => LoopbackResponse {
            ok: false,
            result: None,
            error: Some(error),
        },
    };
    if let Ok(mut line) = serde_json::to_string(&response) {
        line.push('\n');
        let _ = stream.write_all(line.as_bytes()).await;
        let _ = stream.flush().await;
    }
    let _ = stream.shutdown().await;
}

pub(crate) async fn read_request_line(
    stream: &mut TcpStream,
    label: &str,
) -> Result<String, String> {
    let mut reader = BufReader::new(stream).take(MAX_LOOPBACK_FRAME + 1);
    let mut buf = Vec::new();
    let n = reader
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err(format!("empty {label} loopback request"));
    }
    if buf.len() as u64 > MAX_LOOPBACK_FRAME {
        return Err(format!("{label} loopback request exceeds 1 MiB"));
    }
    String::from_utf8(buf).map_err(|e| format!("invalid UTF-8 in {label} request: {e}"))
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn generate_secret_token(seed: u64) -> Result<String, String> {
    let bytes = random_32_bytes(seed)?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

#[cfg(unix)]
fn random_32_bytes(_seed: u64) -> Result<[u8; 32], String> {
    use std::io::Read;
    let mut file = fs::File::open("/dev/urandom").map_err(|e| format!("/dev/urandom: {e}"))?;
    let mut buf = [0_u8; 32];
    file.read_exact(&mut buf)
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(buf)
}

#[cfg(not(unix))]
fn random_32_bytes(seed: u64) -> Result<[u8; 32], String> {
    use sha2::{Digest, Sha256};
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = Sha256::new();
    hasher.update(seed.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    for idx in 0..4_u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(idx ^ tiechui_session::now_ms());
        hasher.update(h.finish().to_le_bytes());
    }
    Ok(hasher.finalize().into())
}

pub(crate) fn validate_session_filename_id(session_id: &str) -> Result<(), String> {
    let bad = session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains('\0');
    if bad {
        return Err(format!("invalid session_id {session_id:?}"));
    }
    Ok(())
}

pub(crate) fn write_credential_atomic<T: Serialize>(
    run_dir: &Path,
    filename_prefix: &str,
    session_id: &str,
    cred: &T,
) -> Result<PathBuf, String> {
    validate_session_filename_id(session_id)?;
    tiechui_config::private::create_dir_all(run_dir)
        .map_err(|e| format!("{}: {e}", run_dir.display()))?;
    let target = run_dir.join(format!("{filename_prefix}-{session_id}.json"));
    reject_if_symlink(&target)?;
    let mut bytes = serde_json::to_vec(cred).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    tiechui_config::private::write_atomic(&target, &bytes)
        .map_err(|err| format!("{}: {err}", target.display()))?;
    Ok(target)
}

pub(crate) fn reject_if_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing to overwrite symlink {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

pub(crate) fn remove_file_quietly(path: &Path) {
    let _ = fs::remove_file(path);
}
