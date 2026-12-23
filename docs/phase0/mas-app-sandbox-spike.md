# Mac App Store / App Sandbox feasibility spike (Track B)

Scope: a one-day local spike. It is a report only and changes no production code.
Source: `aidotmarket/vectoraiz` `native` at `0e8c0304dcb5418cbb89c3a067023ef4fe934505` (vectorAIz 0.0.32).
Refs: Mars `#59635` / `#59694`, Max Ledger `74d41044-7f64-4c23-ae79-c78fc1612199`.
Track A (PR `#172`) owns `app/src-tauri/entitlements.plist`, `scripts/native-package.py` and `docs/install-notes/macos.md`. This spike does not change them. Every MAS item below is proposed as a separate file or a separate cfg-gated path.

## Headline

**Shipping the current app to the Mac App Store is a NO-GO.** Under `com.apple.security.app-sandbox` the build breaks in five places that this spike observed:

1. Document parsing stops working.
2. The AI-apps (MCP) integration stops working.
3. The existing `~/vectorAIz` library is no longer visible.
4. The self-updater is forbidden.
5. Every folder input is a typed path, which the sandbox denies.

**A dual target is a CONDITIONAL GO.** Under that plan:

- The Developer ID DMG stays the full product: CLI, MCP for Claude Desktop and Cursor, the self-updater, and the `sandbox-exec` parser isolation.
- A separate sandboxed MAS `.pkg` target is added behind a `mas` Cargo feature. It has no updater, uses folder pickers with security-scoped bookmarks, keeps the MCP socket in an App Group container, and ships an explicitly reduced MCP story.
- Estimated effort is about 2–3 engineer-weeks over five PRs (sized in §7), plus App Review risk on the MCP helper.

## 0. Local ground-truth probe (macOS 27.3.1, arm64)

The probe used ad-hoc-signed C binaries built in job scratch, outside the repository. One was bundled with `com.apple.security.app-sandbox` only. The other was a helper signed with `app-sandbox` + `com.apple.security.inherit`. The full log is in private job evidence (`mas-sandbox-probe.txt`). The probe containers were deleted afterwards.

| Probe (sandboxed app unless noted) | Result |
|---|---|
| `$HOME` | `/Users/<user>/Library/Containers/<bundle-id>/Data` (re-rooted) |
| `opendir(~/Documents)` with the real home from `getpwuid` | `Operation not permitted` |
| `bind("/tmp/com_vectoraiz_native_si…sock")` (the single-instance plugin's path) | `Operation not permitted` |
| `$HOME/Library/Application Support/vectorAIz/mcp.sock` | 105 bytes, which is ≥ `sun_path` (104). Path too long |
| `AF_UNIX` bind and connect at a short path inside the container, with no network entitlement | OK |
| Outbound TCP without `network.client` | `Operation not permitted` |
| `/usr/bin/sandbox-exec -p '(version 1)(allow default)(deny network*)' …` | `sandbox_apply: Operation not permitted`, **exit 71** (it exits 0 when not sandboxed) |
| `inherit` helper spawned by the sandboxed app | OK; it inherits the container `$HOME` |
| **`inherit` helper launched by a non-sandboxed parent** (a shell, standing in for Claude Desktop or Cursor) | **SIGTRAP, exit 133** |

## 1. Filesystem access and `~/vectorAIz` migration

**Paths at `0e8c030`**

| What | Where | Source |
|---|---|---|
| Library root (index, generations, settings) | `home_dir()/vectorAIz` | `app/src-tauri/src/desktop.rs:1039-1043` (`data_root`) |
| Models, `models.selected.json`, partial downloads, copied PDFium | `~/vectorAIz/models` | `desktop.rs:1046-1048`, `desktop.rs:569-574`, `desktop.rs:1236-1237` |
| PDFium runtime copied out of the bundle | `~/vectorAIz/models/pdfium/lib/libpdfium.dylib` | `desktop.rs:550-560`, `bundled_library.rs:4-22` |
| AI-apps client file and `.mcpb` | `~/vectorAIz/ai-apps/{claude-desktop.client,vectoraiz-claude.mcpb}` | `mcp_apps.rs:472-477`, `mcp_apps.rs:498-503` |
| MCP socket | `$HOME/Library/Application Support/vectorAIz/mcp.sock` | `crates/vz-mcp/src/channel.rs:48-52` |
| Listing and estate review store | `app_local_data_dir()/listing-reviews` | `desktop.rs:1795-1799`, `desktop.rs:2050-2052`, `desktop.rs:2145-2148`, `desktop.rs:2188-2196` |
| SFTP `known_hosts` and default key | `$HOME/Library/Application Support/com.vectoraiz.native/…`, `$HOME/.ssh/id_ed25519` | `crates/vz-pack/src/export.rs:506-514`, `export.rs:743` |
| Single-instance socket | `/tmp/<identifier>_si.sock` | `tauri-plugin-single-instance-2.4.0/src/platform_impl/macos.rs:60-70` |
| Library folder to index | **typed text path** | `app/src/App.tsx:636` → `pipeline_index(folder: String)` `desktop.rs:799-810` |
| Offline model import folder | **typed absolute path** | `App.tsx:693`, `App.tsx:731` → `models_import` `desktop.rs:1477-1503`; check at `models.rs:892-895` |
| Estate inventory roots | **typed full paths** | `app/src/components/EstateInventory.tsx:177-186` |
| Listing transfer destination (local or Gateway folder) | **typed full path** (written) | `app/src/components/ListingReview.tsx:560-562` |
| Temp files | `NamedTempFile::new_in(<data dir>)`, `tempfile` | `mcp_apps.rs:522`; container `$TMPDIR` is fine |
| Symlink checks | `symlink_metadata` + `O_NOFOLLOW` | `crates/vz-core/src/verification.rs:255-275`, `active_index.rs:709-713` |

**What changes under the sandbox**

- `home_dir()` and `$HOME` resolve into `~/Library/Containers/<id>/Data` (probe row 1). `data_root` therefore points silently at an **empty** library inside the container. The user sees a first run: the 635 MB search model is downloaded again and the index is gone. `app_local_data_dir`, `known_hosts` and the MCP socket all move into the container in the same way.
- Every typed path fails with `EPERM` (probe row 2). A sandboxed app reaches user files only through `NSOpenPanel` / `NSSavePanel`, drag-and-drop, or a persisted security-scoped bookmark. Four UI inputs need a picker: the library folder (read-only), model import (read-only), estate roots (read-only), and the transfer destination (read-write). The app currently has no dialog plugin; `app/src-tauri/Cargo.toml` contains only `opener`, `updater` and `single-instance`.
- **PDFium is copied from Resources into the data directory and loaded from there** (`desktop.rs:556-558`, `engine.rs:216-221`, `index.rs:504`). Files a sandboxed app writes are quarantined, and loading executable code from outside the bundle conflicts with Guideline 2.5.2. In MAS builds, load `Contents/Resources/assets/pdfium/lib/libpdfium.dylib` directly.
- SFTP's default `~/.ssh/id_ed25519` (`export.rs:743`) is not reachable. The key must come from a user-selected file (read-only bookmark).
- Symlink checks stay valid. Bookmarks resolve to real paths. `O_NOFOLLOW` is unaffected.
- MCP `get_document` and `get_chunk` answer from index chunks (`mcp_tools.rs:234-250`), not from source files. Search and MCP therefore do not need the document bookmark, but **re-indexing does**.

**Required entitlements and mechanics**

- `com.apple.security.files.user-selected.read-write` (read-write is needed for the transfer destination and the SFTP key folder) and `com.apple.security.files.bookmarks.app-scope`.
- After each picker grant, persist an app-scoped bookmark next to `last_indexed_folder`. On launch, call `startAccessingSecurityScopedResource` before cleanup, re-index or transfer, and stop afterwards. Stale bookmarks must prompt again, with the picker pre-pointed at the previous path.
- The parser worker opens `Request.path` itself (`worker.rs` `Request`, `index.rs:504-510`). The probe showed that `inherit` children share the parent's sandbox. Whether a consumed security-scoped extension is visible to a child spawned afterwards **has to be verified on TestFlight (PR-B4)**. The fallback is for the parent to open the file and pass the descriptor or bytes.

**Migration from the DMG `~/vectorAIz`:** do **not** use `container-migration.plist`. It moves data, which would break a DMG install running on the same Mac. Instead:

- Use a **distinct MAS bundle ID**, for example `com.vectoraiz.mas`, because DMG and MAS builds sharing `com.vectoraiz.native` conflict in LaunchServices and the updater. Note that `com.vectoraiz.native` is hardcoded in the managed-policy lookup at `crates/vz-pack/src/listing_policy.rs:279`, which must become build-dependent.
- Offer a one-time "Import existing vectorAIz library" action. It opens a read-only picker on `~/vectorAIz`, copies `models/*.gguf` (re-verified through the existing `stage_verify_promote_guarded`), and then asks the user to re-select the document folder so the library can be re-indexed.

Do not copy generations byte-for-byte: they record absolute source paths that need a fresh bookmark anyway.

## 2. External binaries and helper processes (critical)

| Binary | Bundled by | Launched by | Status under the sandbox |
|---|---|---|---|
| `vz-parser-worker` | `tauri.stage1.conf.json:11-15`, `native-package.py:248-249` | app, through **`/usr/bin/sandbox-exec -p … worker`** (`crates/vz-core/src/worker.rs:638-645`); located through `current_exe()` sibling (`worker.rs:258-271`) | **BLOCKER.** A nested `sandbox_apply` fails with exit 71, and `worker.rs:523-527` maps that to `parser sandbox failed to start the worker`. **Every document parse fails.** The MAS build must drop the `sandbox-exec` wrapper under `cfg(feature = "mas")` and sign the worker with `app-sandbox` + `inherit`. |
| `vz-vision-ocr` (Swift, `scripts/vision-ocr.swift`) | `native-package.py:250-255` | parser worker, through `current_exe().with_file_name("vz-vision-ocr")` with `env_clear` (`crates/vz-core/src/parsers.rs:324-330`) | OK once signed with `app-sandbox` + `inherit`. The Vision framework is available inside the sandbox; I/O is stdin/stdout only. |
| `vectoraiz-mcp` | `tauri.stage1.conf.json:13` | **external AI clients** (Claude Desktop, Cursor, …), using the path from `mcp_apps::bridge()` `mcp_apps.rs:455-466`, `entry()` `:468-470`; the binary is also **copied into the `.mcpb`** at `mcp_apps.rs:548` | **BLOCKER** (details below). |
| `vectoraiz-cli` | `tauri.stage1.conf.json:14` | developers, and the release verifier (`native-package.py:190-191`) | Headless, with cwd-relative defaults (`crates/vz-cli/src/main.rs:16-21`). In a sandboxed bundle it is either useless (container cwd) or crashes when launched from Terminal (`inherit`, exit 133). **Omit it from MAS.** |
| PDFium `libpdfium.dylib` | `native-package.py:230-233` | `dlopen` from a **copy in the data directory** (§1) | Load in place from Resources, signed as part of the bundle. |
| Python 3.12 + Presidio estate scanner | debug only: `native-package.py:214`, release guard `native-package.py:184-185`, runtime gate `crates/vz-core/src/estate_scan.rs:368-372` | worker → `python/bin/python3.12` (`estate_scan.rs:390`) | Not in release or MAS. If it ever ships, every Mach-O under `python/` needs `app-sandbox` + `inherit` signing. |

**MCP helper verdict.** Under the sandbox, `vectoraiz-mcp` breaks in three ways:

- **(a)** The probe showed that a helper signed with `inherit` and launched by a non-sandboxed process (Claude Desktop or Cursor) is killed with SIGTRAP. That is fatal to MCP stdio.
- **(b)** If the helper is instead signed with `app-sandbox` alone, it gets its own container. The app's socket would then be in the app container (`channel.rs:48-52` uses `$HOME`), where the helper cannot see it. The container path is also over the 104-byte `sun_path` limit for any username longer than 4 characters: 99 + `len(user)` bytes for `com.vectoraiz.native`. `bind_with_retry` would then report "can't open its local channel" (`app/src-tauri/src/mcp_channel.rs:257-276`).
- **(c)** The `--client-file` the helper reads lives in the app's data directory (`mcp_apps.rs:504-509`). From macOS 14, a different app reading another app's container triggers the "access data from other apps" privacy prompt.

**Smallest MCP design that could work:**

- An App Group `com.apple.security.application-groups = <TEAMID>.com.vectoraiz` on both the app and the helper.
- The socket and client file move to `~/Library/Group Containers/<TEAMID>.com.vectoraiz/`, about 66 + `len(user)` bytes.
- `vectoraiz-mcp` is signed `app-sandbox` + `application-groups`, with **no** `inherit` and **no** network entitlements, and with its own identifier and an embedded `__info_plist`.
- Copying the signed helper into the `.mcpb` (`mcp_apps.rs:548`) puts executable code outside the bundle, a likely 2.4.5 / 2.5.2 reviewer objection. MAS should point the client at the in-bundle path instead.
- This has to be proven on TestFlight. **If App Review rejects it, the MAS build ships without AI-apps MCP and the DMG remains the MCP product.**

## 3. Self-updater: must be absent from MAS (Guidelines 2.4.5(vii), 2.5.2)

The updater is always compiled and registered today. There is **no existing feature flag or config switch**: `tauri-plugin-updater` is a non-optional dependency (`app/src-tauri/Cargo.toml:36`), and the stage-1 overlay disables only artifact creation (`tauri.stage1.conf.json:4`). It is wired in at:

- Plugin registration: `desktop.rs:352`. Managed state: `desktop.rs:27`, `desktop.rs:350`.
- Commands `update_check` / `update_install`: `desktop.rs:73-155`. Handler: `desktop.rs:422-423`.
- ACL: `capabilities/self-test.json:14-15`, `build.rs:54-55`. The `build.rs:83-96` check asserts that the handler and the capability stay aligned, so both must be gated together.
- Config: `tauri.conf.json:28-36` (pubkey and the GitHub `latest.json` endpoint).
- UI: an automatic check on startup (`App.tsx:290-295`) and the "Check for updates" button (`App.tsx:740`).

The updater also replaces the `.app` in place, which the sandbox denies.

**Required switch (PR-B3):**

1. Add a `mas` Cargo feature and make the dependency `tauri-plugin-updater = { …, optional = true }` under `updater = ["dep:tauri-plugin-updater"]`, so the MAS binary does not link the updater at all.
2. Put `#[cfg(not(feature = "mas"))]` on the plugin, state, both commands and the handler entries, and make `build.rs` drop `update_*` from `COMMANDS` and the capability when `CARGO_FEATURE_MAS` is set. That needs a second capability file, for example `capabilities/mas.json`.
3. Add a MAS config overlay (for example `tauri.mas.conf.json`) without `plugins.updater`.
4. Hide the UI through a `build_info` / `app_status` flag. `--build-info` already reports features (`main.rs:35-46`); add `mas` there.
5. Add a release check that fails if the MAS bundle contains the strings `latest.json` or `updater`.

## 4. Network, IPC, Keychain, OCR, notifications, single instance

- **`com.apple.security.network.client`: required.** Outbound TCP is denied without it (probe). Uses:
  - Hugging Face model downloads (HTTPS-only, at most 5 redirects to the CDN): `spike/fixtures/models.release.json:6,29`, `app/src-tauri/src/models.rs:445-463`.
  - Optional Anthropic and OpenAI answers: `crates/vz-core/src/cloud_gate.rs:35-36,123`.
  - Seller S3 or R2 bucket uploads: `crates/vz-pack/src/s3.rs:62-88`.
  - SFTP via `russh`: `crates/vz-pack/src/export.rs:528-536,745-790`.
  - Gateway handoff is a local file plus zip (`crates/vz-pack/src/handoff.rs`), not network.
- **`network.server`: not required.** The MCP and IPC channel is `AF_UNIX` (`channel.rs:43-45`), and the probe bound and connected an `AF_UNIX` socket in the container with no network entitlement. There is no TCP listener in release code: the `127.0.0.1` binds are in tests and the smoke-only `a9_test_hook.rs:51-52`. `devUrl http://localhost:1420` (`tauri.conf.json:8`) is used only in dev.
- **Keychain:** the service is `market.ai.vectoraiz` (`crates/vz-core/src/credentials.rs:33-49`), using the legacy keychain through `apple-native-keyring-store` (`crates/vz-core/Cargo.toml:53`).
  - It works inside the sandbox for the app's own items.
  - **No `keychain-access-groups` is needed**, because the helper never reads keys.
  - Items created by the DMG signer are ACL-bound to that signer, so a MAS user re-enters the key. The failure path already maps to `Denied` with copy at `cloud.rs:518`.
  - Only a later move to the data-protection keychain would need an access group and a provisioning profile.
- **Apple Vision OCR:** as in §2. It needs no extra entitlement.
- **Notifications:** none. There is no notification plugin in `app/src-tauri/Cargo.toml` or `app/package.json`.
- **Single instance:** `tauri-plugin-single-instance` uses `/tmp/<id>_si.sock` (registered at `desktop.rs:312`). The sandbox denies `/tmp` (probe). On a non-`NotFound` error the plugin logs and "launches normally" (`macos.rs:28-41`), so it degrades silently rather than crashing. LaunchServices already enforces a single instance for `.app` launches. **Omit the plugin under `mas`.** If a second instance needs to forward arguments, put the socket in the App Group.
- **Opener:** the fixed `https://ai.market/vectoraiz` (`desktop.rs:775-780`), plus open or reveal of the `.mcpb` (`desktop.rs:700-709`). LaunchServices opens are allowed under the sandbox.
- **Managed policy:** `CFPreferences` for the app's own ID (`listing_policy.rs:265-300`) works under the sandbox; only the ID is build-dependent (§1).

**Proposed `entitlements.mas.plist`:** `app-sandbox`, `network.client`, `files.user-selected.read-write`, `files.bookmarks.app-scope`, `application-groups` (only if MCP ships), and `com.apple.application-identifier` / `com.apple.developer.team-identifier` from the profile. Each helper (`vz-parser-worker`, `vz-vision-ocr`) gets **`app-sandbox` + `inherit` only**. Do not set `cs.allow-jit` or `disable-library-validation`.

## 5. Provisioning, privacy and review checklist

- **Certificates and profile:**
  - "Apple Distribution" (formerly "3rd Party Mac Developer Application"): signs the app and every nested Mach-O, innermost first.
  - "Mac Installer Distribution" (formerly "3rd Party Mac Developer Installer"): signs `productbuild --component vectorAIz.app /Applications --sign …`.
  - A **Mac App Store provisioning profile** for the explicit MAS App ID, embedded as `Contents/embedded.provisionprofile` (Tauri `bundle.macOS.files`).
  - Today's signing is ad-hoc (`tauri.stage1.conf.json:18`, `native-package.py:265-268`) and Tauri does not produce a MAS `.pkg`. MAS needs its own `scripts/native-package-mas.py`; Track A's script is not touched. Upload with `xcrun altool` / Transporter, then TestFlight.
- **Info.plist and bundle:**
  - `LSApplicationCategoryType` is required (`bundle.category`); `tauri.conf.json:37-48` has none.
  - A real 1024 px `.icns`: `build.rs:60-70` writes a 32×32 placeholder `gen/icon.png`, which will fail validation.
  - arm64-only is accepted.
  - `minimumSystemVersion 13.0` (`tauri.stage1.conf.json:17`) is fine.
  - The bundle ID must be distinct (§1).
- **`PrivacyInfo.xcprivacy`** (put it in Resources even where macOS enforcement is lax):
  - `NSPrivacyTracking=false` and no tracking domains.
  - Required-reason APIs: FileTimestamp (`verification.rs:115-116` stamps, `C617.1`), DiskSpace (`statvfs`, `models.rs:498-516`, `E174.1`), UserDefaults (`CFPreferences`, `listing_policy.rs:265-300`, `CA92.1`), SystemBootTime (`Instant` / `mach_absolute_time`, `35F9.1`).
  - The App Privacy label is "Data Not Collected" by AIMARKET.
  - The opt-in sending to OpenAI or Anthropic with the user's own key is disclosed and consented in-app (`api_key_disclosure` / `api_key_confirm`). That consent matters for Guideline 5.1.2(i) on third-party AI. **Legal should confirm the label wording.**
- **Export compliance (`ITSAppUsesNonExemptEncryption`):** the app ships non-OS cryptography: `rustls`, `ring`, `aws-lc-rs` and `aes-gcm` (all in `Cargo.lock`), and `russh` (`crates/vz-pack/Cargo.toml:40-41`). They are used for standard TLS and SSH, so the mass-market exemption likely applies. Do **not** hardcode `false` until counsel confirms. Answer the App Store Connect questionnaire, then set the key.
- **Guideline-sensitive behavior to describe in review notes:**
  - GGUF model downloads are data, not code (2.5.2). They are user-initiated and SHA-256-pinned.
  - No updater in MAS (2.4.5(vii)).
  - No code outside the bundle: PDFium is loaded from Resources, and the `.mcpb` binary copy is removed (2.4.5(iii), 2.5.2).
  - No login items or background processes after quit. Exit cancels jobs and removes the socket (`desktop.rs:525-546`).
- **`#vz=` draft export:** absent from all runtime code at `0e8c030`. It appears only in `docs/phase0/deep-link.md`. Listing handoff stays behind `listing-preview-test-switch` (`app/src-tauri/Cargo.toml:9`, `main.rs:37-40`) and managed policy. The MAS release check must assert that `--build-info` features are `[custom-protocol, mas]` only, mirroring `native-package.py:186-188`.

## 6. Recommendation

**Keep the Developer ID DMG as the primary product.** It is the only channel that can keep:

- MCP for arbitrary AI clients
- `vectoraiz-cli`
- the self-updater
- `sandbox-exec` network-deny parser isolation
- the zero-migration `~/vectorAIz` layout

**Add MAS only as a second, reduced target** if store discovery is worth about 2–3 weeks plus review risk. The MAS target:

- is built with the `mas` Cargo feature, a MAS conf overlay and MAS entitlements
- has no updater, no CLI and no single-instance plugin
- uses pickers and bookmarks
- has an explicit library import from a DMG install
- has MCP through an App Group, with a fallback of no MCP

Do not pursue a single sandboxed build for both channels. It would remove MCP for non-sandboxed clients and the parser's network-deny isolation from the DMG users who depend on them.

## 7. Follow-up PRs (sized)

| PR | Content | Size |
|---|---|---|
| **PR-B1** sandbox entitlements and `mas` build flag | `mas` feature; `entitlements.mas.plist`, helper `inherit` plist and `tauri.mas.conf.json` (new files, separate from Track A's); distinct bundle ID and policy ID; `cfg(mas)` drops `sandbox-exec` (`worker.rs:638-645`) and the single-instance plugin; PDFium loaded from Resources; `vectoraiz-cli` omitted; `scripts/native-package-mas.py` with per-Mach-O signing and `productbuild`; `--build-info` reports `mas` | M, 2–3 days |
| **PR-B2** security-scoped bookmarks and container migration | `tauri-plugin-dialog` pickers for the library folder, model import, estate roots, transfer destination and SFTP key; app-scoped bookmark store with start/stop accessing around index, scan and transfer; stale-bookmark re-prompt; "Import existing library" from `~/vectorAIz` (copy and re-verify models, then re-select the folder); worker access proven, or fd/bytes passing | L, 4–5 days |
| **PR-B3** updater disabled in MAS | optional `tauri-plugin-updater` dependency; cfg on plugin, state, commands and handler; `build.rs` plus a MAS capability; MAS conf without `plugins.updater`; UI hidden; release string check | S, 0.5–1 day |
| **PR-B3b** (new) MCP under MAS | App Group socket and client-file paths in `vz-mcp/src/channel.rs` and `mcp_apps.rs`; helper signed `app-sandbox` + `application-groups`; `.mcpb` without the embedded binary copy; or a deliberate "AI apps unavailable in the App Store edition" UI | M, 2–3 days (S if omitted) |
| **PR-B4** TestFlight smoke | App Store Connect record, certificates, profile, real icon, category, `PrivacyInfo.xcprivacy`, encryption answer; TestFlight install verifying parse with `inherit` worker plus OCR, bookmark persistence across relaunch, library import, model download, cloud key prompt, MCP from Claude Desktop (if B3b), and no updater UI | M, 2–3 days plus review latency |

Suggested order: B3, then B1, then B2, then B3b, then B4. B1 and B3 can be reviewed independently. The two items that need product or legal sign-off are the MAS MCP story (B3b ship or omit) and the encryption export answer.
