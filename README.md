# QuestStub

Standalone Rust Windows desktop utility and installer for completing Discord game quests.

## Features
- Native Windows dark-mode UI (`QuestStub.exe`, no Python required)
- Fast startup with local caching, gzipped conditional (`ETag` / `304`) sync from Discord's public detectable API, and live game logo previews
- Runs lightweight placeholder executables (`stub.exe`) inside `games/<id>/` and supports local Discord RPC (`Start RPC`) for games without a Windows `.exe`
- Online web installer (`QuestStub-Setup.exe`) that downloads `QuestStub.exe`, `stub.exe`, and `checksums.sha256` from GitHub Releases

## Building from Source (Windows)

Requirements: Rust (`stable-x86_64-pc-windows-gnu`) and MinGW-w64 (`gcc` + `windres`).

```powershell
cargo test --manifest-path queststub-rs/Cargo.toml --workspace
cargo build --manifest-path queststub-rs/Cargo.toml -p queststub-stub -p queststub-app -p queststub-setup --release
```
