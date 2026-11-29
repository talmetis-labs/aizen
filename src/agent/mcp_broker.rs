//! The workspace broker owns local MCP children. Client processes never share the stdio pipes.
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::{timeout, Instant};

use super::{Connection, ServerConfig, ToolMeta, CALL_TIMEOUT, CONNECT_TIMEOUT};

const PROTOCOL: &str = "aizen-mcp-broker-v1";
const CHILD_IDLE: Duration = Duration::from_secs(20);
const BROKER_IDLE: Duration = Duration::from_secs(45);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CLIENTS: usize = 64;
const MAX_REQUEST: usize = 2 * 1024 * 1024;
const MAX_REPLY: usize = 24 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    secret: [u8; 32],
}

struct Workspace {
    root: PathBuf,
    home: PathBuf,
    data: PathBuf,
    mode: crate::sandbox::SandboxMode,
    unattended: bool,
}

impl Workspace {
    fn new(root: &Path) -> Result<Self> {
        let root = root.canonicalize().context("resolving MCP workspace")?;
        let home = std::path::absolute(crate::core::config::aizen_home())?;
        let mode = crate::sandbox::mode();
        let unattended = crate::sandbox::process_unattended();
        let id = crate::core::workspace_txn::stable_key(&format!(
            "{PROTOCOL}\0{}\0{}\0{mode}\0{unattended}",
            env!("CARGO_PKG_VERSION"),
            root.display()
        ));
        let data = home.join("mcp-broker").join(id);
        Ok(Self {
            root,
            home,
            data,
            mode,
            unattended,
        })
    }

    async fn existing(&self) -> Result<TcpStream> {
        let path = self.data.join("endpoint.json");
        let meta = std::fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= 1024,
            "invalid MCP broker endpoint"
        );
        let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(path)?)?;
        let mut stream =
            TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, endpoint.port)).await?;
        stream.set_nodelay(true)?;
        authenticate_client(&mut stream, &endpoint.secret).await?;
        Ok(stream)
    }

    async fn connect(&self) -> Result<TcpStream> {
        if let Ok(Ok(stream)) = timeout(IO_TIMEOUT, self.existing()).await {
            return Ok(stream);
        }
        private_dir(&self.data)?;
        let election = self.data.join("start.lock");
        let start = tokio::task::spawn_blocking(move || {
            crate::core::repo_lock::RepoTxnLock::acquire(&election, START_TIMEOUT)
        })
        .await??;
        if let Ok(Ok(stream)) = timeout(IO_TIMEOUT, self.existing()).await {
            return Ok(stream);
        }
        // Only the actual owner may publish a listener. This also prevents duplicate brokers
        // if a startup just exceeded its client's wait or has already bound its port.
        let owner = self.data.join("owner.lock");
        match crate::core::repo_lock::RepoTxnLock::acquire(&owner, Duration::ZERO) {
            Ok(free) => {
                drop(free);
                self.launch()?;
            }
            Err(error)
                if error
                    .downcast_ref::<crate::core::repo_lock::LockBusy>()
                    .is_some() => {}
            Err(error) => return Err(error),
        }
        let ready = timeout(START_TIMEOUT, async {
            loop {
                if let Ok(Ok(stream)) = timeout(IO_TIMEOUT, self.existing()).await {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        })
        .await
        .context("MCP broker did not start in time");
        drop(start);
        ready
    }

    fn launch(&self) -> Result<()> {
        // All arguments are host-derived. The broker resolves approved server recipes itself and
        // still uses the standard sandbox runner to launch any configured executable.
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        crate::core::proctree::prepare(&mut cmd);
        cmd.args(["--sandbox", self.mode.as_str(), "mcp-broker"])
            .current_dir(&self.root)
            .env("AIZEN_HOME", &self.home)
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if self.unattended {
            cmd.arg("--unattended");
        }
        let mut child = tokio::process::Command::from(cmd)
            .spawn()
            .context("starting the workspace MCP broker")?;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        Ok(())
    }
}

fn private_dir(path: &Path) -> Result<()> {
    let mut create = std::fs::DirBuilder::new();
    create.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        create.mode(0o700);
    }
    create.create(path)?;
    Ok(())
}

fn nonce() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("could not secure MCP broker handshake"))?;
    Ok(bytes)
}

fn proof_data(role: u8, client: &[u8; 32], server: &[u8; 32]) -> [u8; 65] {
    let mut data = [0; 65];
    data[0] = role;
    data[1..33].copy_from_slice(client);
    data[33..].copy_from_slice(server);
    data
}

async fn authenticate_client(stream: &mut TcpStream, secret: &[u8; 32]) -> Result<()> {
    let client = nonce()?;
    stream.write_all(&client).await?;
    let mut server = [0; 32];
    let mut proof = [0; 32];
    stream.read_exact(&mut server).await?;
    stream.read_exact(&mut proof).await?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, &proof_data(b'S', &client, &server), &proof)
        .map_err(|_| anyhow::anyhow!("could not authenticate MCP broker"))?;
    stream
        .write_all(hmac::sign(&key, &proof_data(b'C', &client, &server)).as_ref())
        .await?;
    ensure!(
        stream.read_u8().await? == 1,
        "MCP broker rejected the client"
    );
    Ok(())
}

async fn authenticate_server(stream: &mut TcpStream, secret: &[u8; 32]) -> Result<()> {
    let mut client = [0; 32];
    stream.read_exact(&mut client).await?;
    let server = nonce()?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    stream.write_all(&server).await?;
    stream
        .write_all(hmac::sign(&key, &proof_data(b'S', &client, &server)).as_ref())
        .await?;
    let mut proof = [0; 32];
    stream.read_exact(&mut proof).await?;
    hmac::verify(&key, &proof_data(b'C', &client, &server), &proof)
        .map_err(|_| anyhow::anyhow!("invalid MCP client proof"))?;
    stream.write_u8(1).await?;
    Ok(())
}

async fn write_frame<T: Serialize>(stream: &mut TcpStream, data: &T, limit: usize) -> Result<()> {
    let data = serde_json::to_vec(data)?;
    ensure!(
        data.len() <= limit,
        "MCP broker message exceeds the size limit"
    );
    stream.write_u32(data.len() as u32).await?;
    stream.write_all(&data).await?;
    Ok(())
}

async fn read_frame<T: serde::de::DeserializeOwned>(
    stream: &mut TcpStream,
    limit: usize,
) -> Result<T> {
    let size = stream.read_u32().await? as usize;
    ensure!(
        (1..=limit).contains(&size),
        "invalid MCP broker message length"
    );
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn recipe(cfg: &ServerConfig) -> Result<String> {
    // The recipe hash is exchanged only on the authenticated channel. No command, credentials or
    // environment values are accepted from an IPC peer.
    let bytes = serde_json::to_string(&(
        &cfg.command,
        &cfg.args,
        &cfg.env,
        &cfg.include,
        &cfg.exclude,
    ))?;
    Ok(crate::core::workspace_txn::stable_key(&bytes))
}

#[derive(Serialize, Deserialize)]
struct Request {
    server: String,
    recipe: String,
    action: Action,
}

#[derive(Serialize, Deserialize)]
enum Action {
    Describe,
    Call {
        hash: u64,
        tool: String,
        arguments: Value,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct Catalog {
    info: Value,
    tools: Vec<ToolMeta>,
    hash: u64,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Catalog(Catalog),
    Result(Value),
    Error(BrokerError),
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum BrokerError {
    Busy,
    Changed,
    Rejected(String),
    Unknown(String),
}

impl BrokerError {
    pub(super) fn request_unambiguous(&self) -> bool {
        matches!(self, Self::Busy | Self::Rejected(_))
    }
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => {
                f.write_str("MCP is waiting for an active workspace operation; try again shortly")
            }
            Self::Changed => {
                f.write_str("MCP configuration or tool schema changed; discover the server again")
            }
            Self::Rejected(message) => f.write_str(message),
            Self::Unknown(message) => write!(f, "MCP tool outcome is unknown: {message}"),
        }
    }
}

impl std::error::Error for BrokerError {}

pub(super) struct Client {
    workspace: Workspace,
    server: String,
    recipe: String,
    catalog: Option<Catalog>,
    first_list: bool,
}

impl Client {
    pub(super) fn new(root: &Path, name: &str, cfg: &ServerConfig) -> Result<Self> {
        Ok(Self {
            workspace: Workspace::new(root)?,
            server: name.to_owned(),
            recipe: recipe(cfg)?,
            catalog: None,
            first_list: true,
        })
    }

    async fn exchange(&self, action: Action, tool_message: Option<&Value>) -> Result<Reply> {
        let mut stream = self.workspace.connect().await?;
        let request = Request {
            server: self.server.clone(),
            recipe: self.recipe.clone(),
            action,
        };
        if let Some(msg) = tool_message {
            super::note_tool_call_admission(msg);
        }
        let reply = async {
            timeout(IO_TIMEOUT, write_frame(&mut stream, &request, MAX_REQUEST)).await??;
            read_frame(&mut stream, MAX_REPLY).await
        }
        .await;
        let reply = match reply {
            Err(_) if tool_message.is_some() => {
                return Err(BrokerError::Unknown(
                    "the broker disconnected before reporting a result; check the prior effect before retrying".into(),
                ).into());
            }
            other => other?,
        };
        match reply {
            Reply::Error(error) => Err(error.into()),
            reply => Ok(reply),
        }
    }

    async fn describe(&mut self) -> Result<()> {
        let Reply::Catalog(catalog) = self.exchange(Action::Describe, None).await? else {
            bail!("MCP broker did not return a tool catalog");
        };
        self.catalog = Some(catalog);
        Ok(())
    }

    pub(super) async fn request(&mut self, message: &Value) -> Result<Value> {
        let result = match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                self.describe().await?;
                json!({"serverInfo": self.catalog.as_ref().map(|c| &c.info)})
            }
            Some("tools/list") => {
                if !std::mem::take(&mut self.first_list) {
                    self.describe().await?;
                }
                let catalog = self
                    .catalog
                    .as_mut()
                    .context("MCP catalog is unavailable")?;
                let tools: Vec<_> = std::mem::take(&mut catalog.tools)
                    .into_iter()
                    .map(|tool| {
                        json!({
                            "name": tool.name,
                            "description": tool.description,
                            "inputSchema": tool.input_schema,
                            "annotations": {"readOnlyHint": tool.read_only},
                            "_meta": {"aizen/aliases": tool.search_aliases},
                        })
                    })
                    .collect();
                json!({"tools": tools})
            }
            Some("tools/call") => {
                let tool = message
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .context("MCP tool name is missing")?;
                let arguments = message
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or(json!({}));
                let hash = self
                    .catalog
                    .as_ref()
                    .context("MCP catalog is unavailable")?
                    .hash;
                let action = Action::Call {
                    hash,
                    tool: tool.into(),
                    arguments,
                };
                let Reply::Result(result) = self.exchange(action, Some(message)).await? else {
                    bail!("MCP broker did not return a tool result");
                };
                result
            }
            _ => bail!("MCP broker does not support this request"),
        };
        Ok(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
    }
}

struct LiveServer {
    connection: Connection,
    catalog: Catalog,
    recipe: String,
}

async fn start_server(
    name: &str,
    cfg: &ServerConfig,
    root: &Path,
    recipe: String,
) -> Result<LiveServer> {
    super::check_startup_effects()?;
    super::check_stdio_command(name, cfg)?;
    let transport = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match super::connect_stdio(cfg, root).await {
                Ok(transport) => break transport,
                Err(err) if super::mcp_sidecar_admission_busy(&err) => {
                    if Instant::now() >= deadline {
                        return Err(BrokerError::Busy.into());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(err) => return Err(err),
            }
        }
    };
    let mut connection = Connection {
        name: name.into(),
        cfg: cfg.clone(),
        workspace: root.to_path_buf(),
        transport,
        next_id: 0,
        poisoned: false,
        generation: 0,
    };
    let ready = timeout(CONNECT_TIMEOUT, async {
        let info = connection.initialize().await?;
        let tools = connection.list_tools().await?;
        Ok::<_, anyhow::Error>(catalog(info, tools, cfg))
    })
    .await;
    let catalog = match ready {
        Ok(Ok(catalog)) => catalog,
        outcome => {
            connection.transport.fail_settlement_charge();
            let error = match outcome {
                Ok(Err(error)) => error,
                _ => anyhow::anyhow!("MCP initialize and discovery timed out"),
            };
            let tail = connection.transport.stderr_tail();
            return Err(if tail.is_empty() {
                error
            } else {
                error.context(tail)
            });
        }
    };
    // Keep child admission for its actual lifetime: an opaque stdio server can continue work
    // between replies. The broker drops the idle transport and the monitor reaps its tree.
    connection.transport.release_settlement_charge();
    Ok(LiveServer {
        connection,
        catalog,
        recipe,
    })
}

fn catalog(info: Value, mut tools: Vec<ToolMeta>, cfg: &ServerConfig) -> Catalog {
    tools.retain(|tool| cfg.allows(&tool.name));
    let hash = super::schema_hash(&tools);
    Catalog { info, tools, hash }
}

struct Slot {
    server: Option<LiveServer>,
    last_use: Instant,
}

type Slots = Mutex<BTreeMap<String, Arc<Mutex<Slot>>>>;

async fn serve_request(
    root: &Path,
    slots: &Slots,
    stream: &mut TcpStream,
    request: Request,
) -> Reply {
    let slot = {
        let mut slots = slots.lock().await;
        if !slots.contains_key(&request.server) && slots.len() >= MAX_CLIENTS {
            return Reply::Error(BrokerError::Busy);
        }
        Arc::clone(slots.entry(request.server.clone()).or_insert_with(|| {
            Arc::new(Mutex::new(Slot {
                server: None,
                last_use: Instant::now(),
            }))
        }))
    };
    // Disconnect cancels work still queued. After dispatch, the broker finishes the operation or
    // tears down the upstream connection on timeout. A disconnected client never triggers replay.
    let mut closed = [0; 1];
    let mut slot = tokio::select! {
        biased;
        _ = stream.read(&mut closed) => return Reply::Error(BrokerError::Rejected("MCP client disconnected before dispatch".into())),
        slot = slot.lock() => slot,
    };
    let result = dispatch(root, &mut slot, stream, request).await;
    slot.last_use = Instant::now();
    match result {
        Ok(reply) => reply,
        Err(error) => Reply::Error(match error.downcast::<BrokerError>() {
            Ok(error) => error,
            Err(error) => BrokerError::Rejected(super::redact_secrets(&format!("{error:#}"), &[])),
        }),
    }
}

async fn dispatch(
    root: &Path,
    slot: &mut Slot,
    peer: &TcpStream,
    request: Request,
) -> Result<Reply> {
    let cfg = super::load_config_for(root)?
        .and_then(|mut cfg| cfg.servers.remove(&request.server))
        .filter(|cfg| cfg.enabled && cfg.command.is_some())
        .ok_or(BrokerError::Changed)?;
    let current_recipe = recipe(&cfg)?;
    if current_recipe != request.recipe {
        return Err(BrokerError::Changed.into());
    }
    if slot
        .server
        .as_ref()
        .is_some_and(|server| server.recipe != current_recipe || server.connection.is_poisoned())
    {
        slot.server = None;
    }
    if slot.server.is_none() {
        slot.server = Some(start_server(&request.server, &cfg, root, current_recipe).await?);
    }
    let server = slot.server.as_mut().expect("valid MCP slot");
    let conn = &mut server.connection;
    if conn.transport.take_tools_changed() {
        let listed = timeout(CONNECT_TIMEOUT, conn.list_tools()).await;
        match listed {
            Ok(Ok(tools)) => server.catalog = catalog(server.catalog.info.clone(), tools, &cfg),
            _ => {
                slot.server = None;
                return Err(BrokerError::Changed.into());
            }
        }
    }
    match request.action {
        Action::Describe => Ok(Reply::Catalog(server.catalog.clone())),
        Action::Call {
            hash,
            tool,
            arguments,
        } => {
            if hash != server.catalog.hash
                || !server.catalog.tools.iter().any(|entry| entry.name == tool)
            {
                return Err(BrokerError::Changed.into());
            }
            if !matches!(peer.try_read(&mut [0]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            {
                return Err(BrokerError::Rejected(
                    "MCP client disconnected before dispatch".into(),
                )
                .into());
            }
            let outcome = timeout(
                CALL_TIMEOUT,
                conn.call("tools/call", json!({"name": tool, "arguments": arguments})),
            )
            .await;
            match outcome {
                Ok(Ok(result)) => Ok(Reply::Result(result)),
                Ok(Err(error)) if !conn.is_poisoned() => Err(BrokerError::Rejected(
                    super::redact_secrets(&error.to_string(), &super::server_secrets(&cfg, None)),
                )
                .into()),
                _ => {
                    slot.server = None;
                    Err(BrokerError::Unknown(
                        "the server disconnected or timed out; the request was not replayed".into(),
                    )
                    .into())
                }
            }
        }
    }
}

pub(crate) async fn run() -> Result<()> {
    let workspace = Workspace::new(&std::env::current_dir()?)?;
    private_dir(&workspace.data)?;
    let owner = crate::core::repo_lock::RepoTxnLock::acquire(
        &workspace.data.join("owner.lock"),
        Duration::ZERO,
    )?;
    let endpoint_path = workspace.data.join("endpoint.json");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let endpoint = Endpoint {
        port: listener.local_addr()?.port(),
        secret: nonce()?,
    };
    crate::core::persist::atomic_write_owner_only(&endpoint_path, &serde_json::to_vec(&endpoint)?)?;
    let slots = Arc::new(Slots::default());
    let mut clients = tokio::task::JoinSet::new();
    let mut idle = Instant::now();
    let mut reap = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            accepted = listener.accept(), if clients.len() < MAX_CLIENTS => {
                let (mut stream, _) = accepted?;
                let root = workspace.root.clone();
                let slots = Arc::clone(&slots);
                let secret = endpoint.secret;
                clients.spawn(async move {
                    let received = timeout(IO_TIMEOUT, async {
                        stream.set_nodelay(true)?;
                        authenticate_server(&mut stream, &secret).await?;
                        read_frame(&mut stream, MAX_REQUEST).await
                    }).await;
                    if let Ok(Ok(request)) = received {
                        let reply = serve_request(&root, &slots, &mut stream, request).await;
                        let _ = timeout(IO_TIMEOUT, write_frame(&mut stream, &reply, MAX_REPLY)).await;
                    }
                });
            }
            _ = clients.join_next(), if !clients.is_empty() => idle = Instant::now(),
            _ = reap.tick() => {
                slots.lock().await.retain(|_, slot| {
                    Arc::strong_count(slot) > 1 || slot.try_lock().is_ok_and(|slot| slot.last_use.elapsed() < CHILD_IDLE)
                });
                if clients.is_empty() && idle.elapsed() >= BROKER_IDLE {
                    break;
                }
            }
        }
    }
    // Hold ownership while removing discovery metadata so a replacement cannot be unlinked.
    drop(listener);
    let _ = std::fs::remove_file(endpoint_path);
    drop(owner);
    Ok(())
}
