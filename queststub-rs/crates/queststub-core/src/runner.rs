use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Instant;

use crate::validation::{is_valid_app_id, split_exe_name, stub_target};
use crate::StubError;

pub trait ProcessHandle {
    fn id(&self) -> u32;
    fn try_wait(&mut self) -> Result<Option<i32>, StubError>;
    fn kill(&mut self) -> Result<(), StubError>;
}

pub trait ProcessSpawner {
    fn spawn(&self, exe: &Path, title: &str, cwd: &Path) -> Result<Box<dyn ProcessHandle>, StubError>;
}

struct StdChild(Child);

impl ProcessHandle for StdChild {
    fn id(&self) -> u32 {
        self.0.id()
    }

    fn try_wait(&mut self) -> Result<Option<i32>, StubError> {
        self.0
            .try_wait()
            .map(|opt| opt.map(|s| s.code().unwrap_or(0)))
            .map_err(|e| StubError::new(e.to_string()))
    }

    fn kill(&mut self) -> Result<(), StubError> {
        self.0.kill().map_err(|e| StubError::new(e.to_string()))?;
        let _ = self.0.wait();
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct StdProcessSpawner;

impl ProcessSpawner for StdProcessSpawner {
    fn spawn(&self, exe: &Path, title: &str, cwd: &Path) -> Result<Box<dyn ProcessHandle>, StubError> {
        let child = Command::new(exe)
            .args(["--title", title])
            .current_dir(cwd)
            .spawn()
            .map_err(|e| StubError::new(format!("could not start {}: {e}", exe.display())))?;
        Ok(Box::new(StdChild(child)))
    }
}

pub struct Session {
    pub key: String,
    pub game_id: String,
    pub game_name: String,
    pub exe_name: String,
    pub target: PathBuf,
    pub pid: u32,
    pub started: Instant,
    proc: Box<dyn ProcessHandle>,
}

impl Session {
    pub fn elapsed_secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }
}

fn files_identical(a: &Path, b: &Path) -> bool {
    let Ok(ma) = fs::metadata(a) else {
        return false;
    };
    let Ok(mb) = fs::metadata(b) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (File::open(a), File::open(b)) else {
        return false;
    };
    let mut ba = [0u8; 8192];
    let mut bb = [0u8; 8192];
    loop {
        let Ok(na) = fa.read(&mut ba) else {
            return false;
        };
        let Ok(nb) = fb.read(&mut bb) else {
            return false;
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

fn file_matches_bytes(path: &Path, expected: &[u8]) -> bool {
    let Ok(m) = fs::metadata(path) else {
        return false;
    };
    if m.len() != expected.len() as u64 {
        return false;
    }
    let Ok(actual) = fs::read(path) else {
        return false;
    };
    actual == expected
}

pub struct Runner {
    pub games_dir: PathBuf,
    pub stub_path: PathBuf,
    pub embedded_stub: Option<&'static [u8]>,
    spawner: Box<dyn ProcessSpawner>,
    pub running: HashMap<String, Session>,
}

impl Runner {
    pub fn new(
        games_dir: impl Into<PathBuf>,
        stub_path: impl Into<PathBuf>,
        embedded_stub: Option<&'static [u8]>,
        spawner: Box<dyn ProcessSpawner>,
    ) -> Self {
        Self {
            games_dir: games_dir.into(),
            stub_path: stub_path.into(),
            embedded_stub,
            spawner,
            running: HashMap::new(),
        }
    }

    pub fn key(game_id: &str, exe_name: &str) -> Result<String, StubError> {
        let segs = split_exe_name(exe_name)?;
        Ok(format!(
            "{}|{}",
            game_id.trim(),
            segs.join("/").to_ascii_lowercase()
        ))
    }

    pub fn start(&mut self, game_id: &str, game_name: &str, exe_name: &str) -> Result<&Session, StubError> {
        let k = Self::key(game_id, exe_name)?;
        if let Some(live) = self.running.get_mut(&k) {
            if live.proc.try_wait()?.is_none() {
                return Err(StubError::new("that executable is already running"));
            }
            self.running.remove(&k);
        }

        let target = stub_target(&self.games_dir, game_id, exe_name)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| StubError::new(format!("could not create {}: {e}", parent.display())))?;
        }

        if self.stub_path.is_file() {
            if !target.exists() || !files_identical(&target, &self.stub_path) {
                fs::copy(&self.stub_path, &target)
                    .map_err(|e| StubError::new(format!("could not write {}: {e}", target.display())))?;
            }
        } else if let Some(bytes) = self.embedded_stub {
            if !target.exists() || !file_matches_bytes(&target, bytes) {
                fs::write(&target, bytes)
                    .map_err(|e| StubError::new(format!("could not write {}: {e}", target.display())))?;
            }
        } else {
            return Err(StubError::new(format!(
                "stub.exe not found at {}",
                self.stub_path.display()
            )));
        }

        let title: String = if game_name.is_empty() {
            "Game".to_string()
        } else {
            game_name.chars().take(150).collect()
        };
        let cwd = target.parent().unwrap_or(&self.games_dir);
        let proc = self.spawner.spawn(&target, &title, cwd)?;
        let pid = proc.id();
        let session = Session {
            key: k.clone(),
            game_id: game_id.trim().to_string(),
            game_name: game_name.to_string(),
            exe_name: exe_name.to_string(),
            target,
            pid,
            started: Instant::now(),
            proc,
        };
        self.running.insert(k.clone(), session);
        Ok(&self.running[&k])
    }

    pub fn reap(&mut self) -> Vec<Session> {
        let mut done_keys = Vec::new();
        for (k, s) in &mut self.running {
            if matches!(s.proc.try_wait(), Ok(Some(_))) {
                done_keys.push(k.clone());
            }
        }
        let mut out = Vec::with_capacity(done_keys.len());
        for k in done_keys {
            if let Some(s) = self.running.remove(&k) {
                out.push(s);
            }
        }
        out
    }

    pub fn stop(&mut self, key: &str) -> bool {
        let Some(mut s) = self.running.remove(key) else {
            return false;
        };
        if matches!(s.proc.try_wait(), Ok(None)) {
            let _ = s.proc.kill();
        }
        true
    }

    pub fn stop_all(&mut self) -> usize {
        let keys: Vec<String> = self.running.keys().cloned().collect();
        let mut n = 0;
        for k in keys {
            if self.stop(&k) {
                n += 1;
            }
        }
        n
    }

    pub fn cleanup(&self) -> (Vec<String>, Vec<String>) {
        let mut removed = Vec::new();
        let mut errors = Vec::new();
        if !self.games_dir.is_dir() {
            return (removed, errors);
        }
        let busy: HashSet<&str> = self.running.values().map(|s| s.game_id.as_str()).collect();
        let Ok(entries) = fs::read_dir(&self.games_dir) else {
            return (removed, errors);
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            let Some(name) = d.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&d) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() || !is_valid_app_id(name) {
                continue;
            }
            if busy.contains(name) {
                continue;
            }
            match fs::remove_dir_all(&d) {
                Ok(()) => removed.push(name.to_string()),
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        (removed, errors)
    }
}
