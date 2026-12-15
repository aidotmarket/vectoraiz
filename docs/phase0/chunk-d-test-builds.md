# Phase 0 chunk D test builds

The workspace Cargo version is authoritative; `scripts/native-version.py --write` derives the UI, npm lockfile, Cargo.lock workspace-member and Tauri versions. CI rejects drift. Stage 1 starts at `0.0.1`.

`native-ci.yml` builds on hosted Apple Silicon `macos-15` runners. Artifacts contain the ad-hoc signed DMG and `.app.tar.gz` update archive, notices and a provenance manifest with file sizes and hashes. All Mach-O leaves and the app container are signed and verified.

Models are excluded. Packaging clears stale generated resources and copies only the platform PDFium runtime library, model metadata and notices. Parser worker, CLI and MCP binaries are included; macOS includes the Vision OCR helper. CI's `.assets` model cache is never copied. For this spike, import the pinned GGUF files named in `spike/fixtures/models.json` into `~/vectorAIz/models/`. The installed app uses this user-owned directory and copies PDFium there as needed. Automatic model download/import UI is Phase 1 work.

Fresh-runner stand-ins install the downloaded artifacts, drive the installed WebView self-test and uninstall while checking a persistent data sentinel. Every external step has a deadline and prints progress immediately. UI and pipeline logs are retained even on failure.

Notices include Rust licence text, bundled npm licence text, PDFium, llama.cpp and provisional model notices. `LICENSE` is unchanged.

## Signed publish dry run

Install UI dependencies with `cd app && npm ci`; install Minisign on Koskadeux. Then run:

```sh
scripts/publish-test-build.sh --dry-run --version 0.0.1 \
  --commit <full-PR-head-SHA> --run-id <successful-native-ci-run-id> \
  --output /var/tmp/vectoraiz-dry-run-<unique-suffix>
```

The output directory must be new. The script checks the workflow, commit and CI attempt, the successful release installer execution step, the packaged desktop's production feature set and artifact hashes. It records recent Docker tags from GitHub's API. It generates a throwaway Tauri key pair, signs the macOS update archive with a version-bound signature, verifies with Minisign, and writes `latest.json` with a `darwin-aarch64` entry, the archive’s `.sig` file, `SHA256SUMS` and evidence containing the verification public key. It lists assets without uploading. It never reads the real private key. Temporary key files are deleted when the command exits.

The embedded public key is the 2026-10-22 replacement. A future explicitly authorized `--publish` run accepts only successful `native` push builds and reads the two approved updater secrets from Infisical Cloud (`ai-market`, project `4a79065b-76db-4c4a-917d-ae6dc93f2686`, `prod`, `/koskadeux`) through the isolated Cloud helper with legacy environment overrides removed. It derives the signing public key and refuses any mismatch with the embedded key before signing or uploading. Key material is passed through process environment or private temporary files with signer output suppressed.

The default release target is `aidotmarket/vectoraiz`. Publication binds `native-v<version>` to the validated source commit. An override with `--dest` also requires the destination to contain that commit. The previous `aidotmarket/vectoraiz-test-builds` channel remains available for legacy update acceptance. The publisher checks that GitHub resolves the published tag to the validated commit and that `releases/latest` points to that tag. Create every future Docker `v1.x` release in this repository with `--latest=false` to preserve the Mac updater feed.

Packaging PRs and pushes to `native` build and exercise the release DMG on Apple Silicon. The release bundle omits the estate Python runtime because the estate scanner and listing preview require debug assertions. CI mounts the DMG, verifies the app signature and runtime resources, reads the desktop executable's build info, and runs the bundled CLI self-test.

## Update acceptance

`native-update-test.yml` accepts `from_version`, `to_version`, `channel` and `dry_check` via `workflow_dispatch`. Its default dry check also runs on PRs and native build-branch pushes on Apple Silicon, validating ascending stage 1 versions and the exact configured latest.json endpoint without requiring unpublished releases.

The first public release has no public predecessor. For that release, use the default `legacy` channel to exercise the existing `0.0.30` to `0.0.31` signed update fixture. The public DMG gets the separate release installer check. Once a public predecessor exists, select `public` and enter the published version pair while the predecessor's debug CI installer is still retained. The stand-in invokes the signed updater, verifies the installed version, CLI self-test and runtime resources, then uninstalls and checks that user data persists. The workflow retains reports and logs.
