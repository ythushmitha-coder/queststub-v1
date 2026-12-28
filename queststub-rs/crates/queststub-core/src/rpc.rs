use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::validation::is_valid_app_id;
use crate::StubError;

pub trait PipeStream: Read + Write + Send {}
impl<T: Read + Write + Send> PipeStream for T {}

pub trait PipeConnector: Send + Sync {
    fn open(&self, path: &str) -> Result<Box<dyn PipeStream>, std::io::Error>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct StdPipeConnector;

impl PipeConnector for StdPipeConnector {
    fn open(&self, path: &str) -> Result<Box<dyn PipeStream>, std::io::Error> {
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Box::new(f))
    }
}

fn ipc_send(pipe: &mut dyn PipeStream, op: u32, payload: &Value) -> Result<(), StubError> {
    let data = serde_json::to_vec(payload).map_err(|e| StubError::new(e.to_string()))?;
    let mut frame = Vec::with_capacity(8 + data.len());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
    frame.extend_from_slice(&data);
    pipe.write_all(&frame)?;
    pipe.flush()?;
    Ok(())
}

fn ipc_recv(pipe: &mut dyn PipeStream) -> Result<(u32, Value), StubError> {
    let mut hdr = [0u8; 8];
    pipe.read_exact(&mut hdr)?;
    let op = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if len > 1_000_000 {
        return Err(StubError::new("Discord IPC frame too large"));
    }
    let mut body = vec![0u8; len];
    pipe.read_exact(&mut body)?;
    let val: Value = serde_json::from_slice(&body)
        .map_err(|e| StubError::new(format!("bad Discord IPC JSON: {e}")))?;
    Ok((op, val))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
    pub global_name: String,
}

fn extract_discord_user(val: &Value) -> Option<DiscordUser> {
    let u = val.pointer("/data/user")?.as_object()?;
    let id = u.get("id")?.as_str()?.trim();
    let username = u.get("username")?.as_str()?.trim();
    if id.is_empty() || username.is_empty() {
        return None;
    }
    let global_name = u
        .get("global_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    Some(DiscordUser {
        id: id.to_string(),
        username: username.to_string(),
        global_name,
    })
}

fn connect_and_handshake(
    gid: &str,
    connector: &dyn PipeConnector,
) -> Result<(Box<dyn PipeStream>, Option<DiscordUser>), StubError> {
    let mut pipe: Option<Box<dyn PipeStream>> = None;
    let mut last_err = None;
    for i in 0..10 {
        let path = format!(r"\\.\pipe\discord-ipc-{i}");
        match connector.open(&path) {
            Ok(p) => {
                pipe = Some(p);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut pipe = pipe.ok_or_else(|| {
        StubError::new(format!(
            "Discord is not running or IPC pipe unavailable ({}).",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "pipe not found".to_string())
        ))
    })?;

    ipc_send(&mut *pipe, 0, &json!({ "v": 1, "client_id": gid }))?;
    let (_, hs) = ipc_recv(&mut *pipe)?;
    if hs.get("evt").and_then(|v| v.as_str()) == Some("ERROR") {
        let msg = hs
            .pointer("/data/message")
            .and_then(|v| v.as_str())
            .unwrap_or("handshake rejected");
        return Err(StubError::new(format!("Discord RPC error: {msg}")));
    }
    let user = extract_discord_user(&hs);
    Ok((pipe, user))
}

/// Probe Discord's local IPC READY handshake to identify the signed-in Discord user without changing Rich Presence.
pub fn probe_discord_user(game_id: &str, connector: &dyn PipeConnector) -> Option<DiscordUser> {
    let gid = game_id.trim();
    if !is_valid_app_id(gid) {
        return None;
    }
    connect_and_handshake(gid, connector).ok().and_then(|(_, user)| user)
}

pub struct DiscordRpc {
    connector: Box<dyn PipeConnector>,
    pipe: Option<Box<dyn PipeStream>>,
    pub game_id: Option<String>,
    pub game_name: Option<String>,
    pub user: Option<DiscordUser>,
    started: Option<Instant>,
}

impl DiscordRpc {
    pub fn new(connector: Box<dyn PipeConnector>) -> Self {
        Self {
            connector,
            pipe: None,
            game_id: None,
            game_name: None,
            user: None,
            started: None,
        }
    }

    pub fn active(&self) -> bool {
        self.pipe.is_some()
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started.map(|s| s.elapsed().as_secs()).unwrap_or(0)
    }

    pub fn start(&mut self, game_id: &str, game_name: &str) -> Result<(), StubError> {
        let gid = game_id.trim();
        if !is_valid_app_id(gid) {
            return Err(StubError::new(format!("bad application id {:?}", gid)));
        }
        self.stop();

        let (mut pipe, user) = connect_and_handshake(gid, &*self.connector)?;

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let nonce = format!("{}-{}", std::process::id(), ts);
        ipc_send(
            &mut *pipe,
            1,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": {
                    "pid": std::process::id(),
                    "activity": { "timestamps": { "start": ts } }
                },
                "nonce": nonce
            }),
        )?;
        let (_, resp) = ipc_recv(&mut *pipe)?;
        if resp.get("evt").and_then(|v| v.as_str()) == Some("ERROR") {
            let msg = resp
                .pointer("/data/message")
                .and_then(|v| v.as_str())
                .unwrap_or("activity rejected");
            return Err(StubError::new(format!("Discord RPC error: {msg}")));
        }

        self.pipe = Some(pipe);
        self.game_id = Some(gid.to_string());
        self.game_name = Some(game_name.to_string());
        self.user = user;
        self.started = Some(Instant::now());
        Ok(())
    }

    pub fn stop(&mut self) -> bool {
        let was_active = self.pipe.is_some();
        self.pipe = None;
        self.game_id = None;
        self.game_name = None;
        self.user = None;
        self.started = None;
        was_active
    }
}
