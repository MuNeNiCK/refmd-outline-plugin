# refmd-outline-plugin (`me.munenick.outline`)

Outline Wiki ([getoutline.com](https://www.getoutline.com) / self-hosted Outline) integration plugin for [RefMD](https://refmd.io), compiled to a single Micro-WASI WebAssembly module (`wasm32-wasip1`).

---

## Features / 主な機能

- **Bidirectional Collection Sync (双方向同期 & 3-way マージ)**
  - Maps an Outline Collection (including nested `parentDocumentId` hierarchies) to a RefMD workspace folder (e.g., `Outline/`).
  - Supports **Bidirectional**, **Pull only (Outline → RefMD)**, and **Push only (RefMD → Outline)** modes.
  - Concurrent non-overlapping edits on both sides merge cleanly line-by-line; overlapping edits write conflict markers (`<<<<<<< RefMD` / `>>>>>>> Outline`) locally without corrupting the live Outline document.
  - Optional background auto-sync every 15 minutes (`auto-sync` task).
- **Single-Note Commands (単発コマンド)**
  - **Outline: Publish or update active note** — Pushes the active Markdown note to Outline (or updates its linked Outline document).
  - **Outline: Publish active note to collection…** — Interactive collection picker dialog for publishing any note.
  - **Outline: Pull latest for active note** — Fetches the latest text & title from Outline into the active note.
  - **Outline: Search and import document…** — Dynamic live search against Outline (`/api/documents.search`) to import and open documents in RefMD.
  - **Outline: Unlink active note** — Unlinks a note without deleting local or remote content.
- **Settings & Sidebar Sync Panel (設定画面・サイドバーパネル)**
  - Localized in **English** and **日本語**.
  - Device-local encrypted API key storage via RefMD `credentials`.

---

## Installation / インストール方法

In RefMD (**Desktop** or **Web**), open **Settings → Plugins** (or **Workspace settings → Plugins**), click **Install → From URL**, and enter the GitHub Pages URL (served with `Access-Control-Allow-Origin: *` for RefMD Web compatibility):

```text
https://munenick.github.io/refmd-outline-plugin/refmd_outline_plugin.wasm
```

*(Direct binaries and SHA-384 checksums are also archived on [GitHub Releases](https://github.com/MuNeNiCK/refmd-outline-plugin/releases).)*

### Required Capability Grants / 権限の付与

After installing, grant the following permissions to the plugin in RefMD:

1. `documents:read` & `documents:write` (for the workspace(s) you want to synchronize)
2. `credentials` (to store your Outline `ol_api_...` token encrypted on your device)
3. `notifications` (optional, for sync/publish toast notifications)
4. **Allowed Server Origin (`network:user`)**: add your Outline origin, for example:
   - Outline Cloud: `https://app.getoutline.com`
   - Self-hosted: `https://wiki.example.com`

### Configuration / 初期設定

1. Generate an API key in Outline (**Settings → API → Create API Key**).
2. In RefMD, open the **Outline Sync** plugin settings page.
3. Enter your **Outline Server URL** and **API Key**, then click **Test connection** (接続テスト).
4. Choose your **Target Collection**, **Workspace Folder** (default: `Outline`), and **Sync Direction**, then click **Save settings**.
5. Click the **Outline: Synchronize now** button in the ribbon or open the **Outline** right-sidebar panel!

> **Note for RefMD Web Client (Outline API CORS)**:
> Installing `.wasm` via the `munenick.github.io` URL above works directly on both RefMD Desktop and Web. When communicating with your Outline server from RefMD Web, browser workers require your Outline server's `/api/*` endpoint to allow cross-origin requests via CORS headers.

---

## Building from Source / ソースからのビルド

```sh
rustup target add wasm32-wasip1
cargo test
cargo build --target wasm32-wasip1 --release
```

The packed WebAssembly plugin module is emitted at:

```text
target/wasm32-wasip1/release/refmd_outline_plugin.wasm
```

Inspect with the RefMD CLI:

```sh
refmd plugin inspect target/wasm32-wasip1/release/refmd_outline_plugin.wasm
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
