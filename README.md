# QuestStub

Standalone Rust Windows desktop utility and installer for completing Discord game quests.

## Features
- Native Windows dark-mode UI (`QuestStub.exe`, no Python required)
- Fast startup with local caching, gzipped conditional (`ETag` / `304`) sync from Discord's public detectable API, and live game logo previews
- Runs lightweight placeholder executables (`stub.exe`) inside `games/<id>/` and supports local Discord RPC (`Start RPC`) for games without a Windows `.exe`
- Online web installer (`QuestStub-Setup.exe`) that downloads `QuestStub.exe`, `stub.exe`, and `checksums.sha256` from GitHub Releases
- Remote access & ban control via [`banlist.json`](banlist.json)

## Banning Users / Kill Switch

Edit `banlist.json` in the `main` branch and commit/push:

```json
{
  "kill_switch": false,
  "min_version": "1.0.0",
  "banned_ids": [
    "64-char-sha256-device-id",
    { "id": "another-64-char-sha256-device-id", "reason": "Custom ban reason" }
  ],
  "message": "Your access to QuestStub has been suspended."
}
```

- Each user's **Device ID** (a one-way SHA-256 hash of their Windows `MachineGuid`) appears in the app log and can be copied with **Copy Device ID**.
- Access verification is **fail-closed**: if `banlist.json` is unreachable, the user is blocked from starting stubs or RPC.
- Set `"kill_switch": true` to disable all clients immediately, or raise `"min_version"` to require an update.

## Building from Source (Windows)

Requirements: Rust (`stable-x86_64-pc-windows-gnu`) and MinGW-w64 (`gcc` + `windres`).

```powershell
cargo test --manifest-path queststub-rs/Cargo.toml --workspace
cargo build --manifest-path queststub-rs/Cargo.toml -p queststub-stub -p queststub-app -p queststub-setup --release
```
