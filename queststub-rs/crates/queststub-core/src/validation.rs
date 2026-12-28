use std::path::{Component, Path, PathBuf};

use crate::{StubError, MAX_PATH_LEN};

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

pub fn is_valid_app_id(app_id: &str) -> bool {
    let s = app_id.trim();
    (5..=25).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn has_illegal_char(segment: &str) -> bool {
    segment.chars().any(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 0x20
    })
}

/// Turn a detectable-list executable name into safe relative path segments.
pub fn split_exe_name(name: &str) -> Result<Vec<String>, StubError> {
    let mut n = name.trim();
    if let Some(rest) = n.strip_prefix('>') {
        n = rest;
    }
    let normalized = n.replace('\\', "/");
    let parts: Vec<String> = normalized
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .map(|p| p.to_string())
        .collect();

    if parts.is_empty() {
        return Err(StubError::new("empty executable name"));
    }

    for p in &parts {
        if p == ".." {
            return Err(StubError::new(format!("path traversal in {:?}", name)));
        }
        if has_illegal_char(p) {
            return Err(StubError::new(format!("illegal character in {:?}", name)));
        }
        if p.ends_with(' ') || p.ends_with('.') {
            return Err(StubError::new(format!("trailing space or dot in {:?}", name)));
        }
        if p.len() > 100 {
            return Err(StubError::new(format!("segment too long in {:?}", name)));
        }
        let stem = p.split('.').next().unwrap_or("").to_ascii_lowercase();
        if RESERVED_WINDOWS_NAMES.contains(&stem.as_str()) {
            return Err(StubError::new(format!("reserved Windows name in {:?}", name)));
        }
    }

    let last = parts.last().expect("non-empty parts");
    if !last.to_ascii_lowercase().ends_with(".exe") {
        return Err(StubError::new(format!("not an .exe: {:?}", name)));
    }

    Ok(parts)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// Resolve the target executable path inside `games/<id>/...`, verifying containment and length.
pub fn stub_target(games_dir: &Path, app_id: &str, exe_name: &str) -> Result<PathBuf, StubError> {
    let app_id = app_id.trim();
    if !is_valid_app_id(app_id) {
        return Err(StubError::new(format!("bad application id {:?}", app_id)));
    }
    let segs = split_exe_name(exe_name)?;
    let abs_games = if games_dir.is_absolute() {
        normalize_lexical(games_dir)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_lexical(&cwd.join(games_dir))
    };
    let base = abs_games.join(app_id);
    let mut target = base.clone();
    for s in &segs {
        target.push(s);
    }
    let resolved = normalize_lexical(&target);
    if resolved.to_string_lossy().len() > MAX_PATH_LEN {
        return Err(StubError::new(
            "path too long; move QuestStub to a shorter folder",
        ));
    }
    if !resolved.starts_with(&base) {
        return Err(StubError::new(format!("{:?} would escape its folder", exe_name)));
    }
    Ok(games_dir.join(app_id).join(segs.iter().collect::<PathBuf>()))
}

/// Build a safe fallback `.exe` name from a game's display name.
pub fn default_exe_name(game_name: &str) -> String {
    let cleaned: String = game_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(40)
        .collect();
    let candidate = if cleaned.is_empty() {
        "game.exe".to_string()
    } else {
        format!("{cleaned}.exe")
    };
    if split_exe_name(&candidate).is_ok() {
        candidate
    } else {
        "game.exe".to_string()
    }
}
