# vectorAIz

**Private local search for messy folders on your Mac.** By [ai.market](https://ai.market/vectoraiz).

Point vectorAIz at a folder of PDF, Word, Excel, PowerPoint, Markdown, HTML or text files and search it by meaning or by exact keyword, right on your Mac. Pages in scanned PDFs are read with Apple's text recognition on your Mac. You don't need an account to search. For written answers, download an answer model that runs on your Mac, use your own Anthropic or OpenAI API key, or connect Claude Desktop and ask in Claude.

## Who it is for

vectorAIz is a free beta for a Mac with Apple Silicon (M1 or later) running macOS 13 or later. Search needs a 635 MB model, which you download once on first run. There is no Windows or Intel Mac version.

Preparing data for sale on ai.market is not part of the public download of vectorAIz.

## Download

- [ai.market/vectoraiz/download](https://ai.market/vectoraiz/download): the current version, and how to open the beta the first time.
- [GitHub releases](https://github.com/aidotmarket/vectoraiz/releases): Mac releases are tagged `native-v*` and come as `vectorAIz_<version>_aarch64.dmg`.

This beta is not yet signed with an Apple Developer ID or notarized by Apple, so macOS warns you the first time you open it. The download page shows the steps.

## Documentation

[ai.market/vectoraiz/docs](https://ai.market/vectoraiz/docs) covers setup, the files it reads, models, where your library is stored, network activity and Claude Desktop.

## Privacy

Your documents, the search index and your questions stay on your Mac unless you connect an AI app or service. vectorAIz connects to other services only when you download a model (Hugging Face), when it checks for updates (GitHub), when you use your own API key (Anthropic or OpenAI) and when you connect an AI app. With your own API key, your question and the matching passages go to that provider; a connected AI app such as Claude Desktop can read whole documents in your library. vectorAIz has no analytics, advertising identifiers or usage tracking. It sends nothing to ai.market. In the app, see Settings, then Network activity and diagnostics. Details: [What leaves your Mac](https://ai.market/vectoraiz#privacy) and the [privacy notice](https://ai.market/legal/privacy#vectoraiz).

## Licence

vectorAIz is source-available under the [Elastic License 2.0](LICENSE). It is **not** open source: among other limits, you may not provide it to third parties as a hosted or managed service that gives users access to any substantial set of its features or functionality. See also [ai.market/legal/vectoraiz-license](https://ai.market/legal/vectoraiz-license).

## Source and building

The Mac app's source is on the [`native`](https://github.com/aidotmarket/vectoraiz/tree/native) branch. Each release is tagged, for example [`native-v0.0.32`](https://github.com/aidotmarket/vectoraiz/tree/native-v0.0.32). It is a Tauri app: a Rust workspace (`crates/`, `app/src-tauri/`) with a React UI in `app/`.

```bash
git clone --branch native https://github.com/aidotmarket/vectoraiz.git
```

The branch pins Rust 1.90.0 (`rust-toolchain.toml`) and Node 22.20.0 (`.nvmrc`); CI runs the build scripts with Python 3.12. The build is defined by the `build` job in [`.github/workflows/native-ci.yml`](https://github.com/aidotmarket/vectoraiz/blob/native/.github/workflows/native-ci.yml) on that branch, which runs on GitHub's macOS 15 runners. There is no separate local build script yet; some steps, such as `scripts/install-protoc.py`, expect the GitHub Actions environment.

## Earlier Docker app

This `main` branch still holds the source of the earlier vectorAIz Docker app (FastAPI and React, run with Qdrant and PostgreSQL through Docker Compose). Its last release is v1.20.49. Its installation instructions, including the `get.vectoraiz.com` installer, are in [docs/docker-app.md](docs/docker-app.md).

## Links

- [ai.market/vectoraiz](https://ai.market/vectoraiz): product page
- [Issues](https://github.com/aidotmarket/vectoraiz/issues): bug reports
