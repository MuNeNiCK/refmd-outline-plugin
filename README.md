# refmd-outline-plugin (`me.munenick.outline`)

Workspace-scoped Outline Wiki ([getoutline.com](https://www.getoutline.com) / self-hosted Outline) collection synchronization plugin for [RefMD](https://refmd.io), compiled to a single Micro-WASI WebAssembly module (`wasm32-wasip1`).

---

## Features / 主な機能

- **Workspace-Scoped Collection Sync (ワークスペース単位の双方向同期 & 3-way マージ)**
  - Maps an Outline Collection (including nested `parentDocumentId` hierarchies) to a RefMD workspace folder (default: `Outline`, auto-created on sync).
  - Supports **Bidirectional**, **Pull only (Outline → RefMD)**, and **Push only (RefMD → Outline)** modes.
  - Concurrent non-overlapping edits on both sides merge cleanly line-by-line; overlapping edits write conflict markers (`<<<<<<< RefMD` / `>>>>>>> Outline`) locally without corrupting the live Outline document.
  - Optional background auto-sync every 15 minutes (`auto-sync` task) and an **Outline: Synchronize now** ribbon command.
- **Image Import (添付画像の自動取り込み)**
  - Downloads Outline attachments (`/api/attachments.redirect?id=...`) on pull, stores them via RefMD attachments (`attachment.create`), and restores original Outline attachment URLs when pushing text edits back.
  - Supports both same-origin Outline storage and cross-origin object storage (S3 / R2 / MinIO, without forwarding your Outline API key).
- **Per-Workspace Config & Device-Local Credentials**
  - Localized in **English** and **日本語**.
  - Outline URL, collection, and folder are configured per workspace; your API key stays encrypted on your device via RefMD `credentials`.

---

## Installation / インストール方法

In RefMD (**Desktop** or **Web**), open **Workspace settings → Plugins**, click **Install → From URL**, and enter the GitHub Pages URL:

```text
https://munenick.github.io/refmd-outline-plugin/refmd_outline_plugin.wasm
```

*(Direct binaries and SHA-384 checksums are also archived on [GitHub Releases](https://github.com/MuNeNiCK/refmd-outline-plugin/releases).)*

### Required Capability Grants / 権限の付与

After enabling the plugin in your workspace, grant:

1. `documents:read` & `documents:write`
2. `credentials` (to store your Outline `ol_api_...` token encrypted on your device)
3. `notifications` (optional, for sync notifications)
4. **Allowed Server Origin (`network:user`)**: add your Outline origin (and your S3/R2 storage origin if Outline redirects images to a separate domain), for example:
   - Outline Cloud: `https://app.getoutline.com`
   - Self-hosted: `https://wiki.example.com`

### Configuration / 初期設定

1. Generate an API key in Outline (**Settings → API → Create API Key**).
2. In RefMD, open **Workspace settings → Outline Sync**.
3. Enter your **Outline Server URL** and **API Key**, then click **Connect & load collections** (接続してコレクションを取得).
4. Choose your **Target Collection**, **Workspace Folder** (default: `Outline`), and **Sync Direction**, then click **Save settings** or **Sync now**.

> **Note for RefMD Web Client**:
> Install the **RefMD Companion** browser extension (or configure CORS on your Outline server) to allow RefMD Web to communicate with self-hosted Outline instances.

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

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.
