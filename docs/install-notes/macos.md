# macOS install notes

Apple Silicon, macOS 13 or later. There are two kinds of build:

- **Signed and notarized builds** are signed with ai.market's Apple Developer ID and notarized by Apple. The ticket is stapled to both the app and the DMG, so macOS can check it offline.
- **Ad-hoc test builds** (legacy stage 1 tester builds) are not notarized. macOS blocks them until you allow them by hand.

To check which kind you have, run `spctl --assess --type execute --verbose=4 /Applications/vectorAIz.app` in Terminal. A signed and notarized build shows `accepted` and `source=Notarized Developer ID`. An ad-hoc build is rejected.

1. Open the DMG and drag vectorAIz into Applications. Eject the DMG.
2. Open vectorAIz.
   - **Signed and notarized build:** macOS may ask once whether to open an app downloaded from the internet. Choose **Open**. There is no **Open Anyway** step. If macOS says the app is damaged or cannot be checked, do not override the warning. Download the DMG again from the official release.
   - **Ad-hoc test build:** on macOS 15 (the sequence verified so far), macOS says it was not opened; choose **Done**. Open System Settings → Privacy & Security, scroll to Security and choose **Open Anyway**, choose **Open Anyway** again in the dialog, then enter an administrator user name and password. Only do this for a build supplied by the project.
3. Click **Run self-test**. The result should say `OK` and show the installed version.
4. macOS may show a keychain prompt when vectorAIz reads its stored secrets from your login keychain. Choose **Always Allow** (enter your login password if asked). With ad-hoc test builds the signature changes on every update, so the prompt can return after each update. With signed builds it should appear only once. Expect it once more when you first move from an ad-hoc test build to a signed build, because the signer changes.

Collections, indexes and settings use `~/vectorAIz` (recipe indexes are in `indexes/`, selected by `active-index.json`; `phase0-index` is the legacy fallback). To uninstall, quit the app and move `/Applications/vectorAIz.app` to Trash. Uninstall preserves `~/vectorAIz`; remove that folder yourself only if you want to delete the data.

At launch, vectorAIz checks for updates. You can also choose **Check for updates**. When the banner says “vectorAIz <version> is available”, choose **Install and restart** to download, verify the signature, replace the app and restart on that version. Nothing downloads or installs until you click it. **Later** hides the banner until the next launch. Installation is disabled while indexing, search or chat is running. If Applications is not writable, macOS asks for an administrator password. After restarting, run the self-test. If the keychain prompt described above appears, choose **Always Allow**.

If checking fails, try **Check for updates** later. If installation fails, the banner shows the error and the app keeps running. A download or signature failure leaves the current app unchanged; an installation error may mean the previous app could not be restored, so follow the error details. As a manual fallback, download the newer DMG from the test-build releases and replace the app in Applications. Updates and replacing the app do not touch `~/vectorAIz`. By-hand macOS results: `docs/phase0/install-evidence/`.

On first run, choose **Download search model (635 MB)** before indexing or searching. The search model (bge-m3 Q8_0, MIT) is 634,553,760 bytes. Written answers are optional. vectorAIz offers an answer model sized for your Mac's memory the first time you ask a question: 2.5 GB below 16 GB of RAM, 5.2 GB from 16 GB, and 20.4 GB from 32 GB (see [default pins](../phase0/default-pins.md)). Downloads start only after your click, and size and SHA-256 must match before a model is installed. **Cancel** or quitting keeps the partial download; choose **Retry** or Download again to resume. Allow enough free space for the remaining download.

For an offline or restricted network, an administrator can use `python scripts/fetch-assets.py --models spike/fixtures/models.release.json --ram-gb <RAM in GB> --out <folder>` from a vectorAIz checkout on a connected machine. This also fetches PDFium and the answer model for that memory size. Copy only the model files you need, for example `bge-m3-Q8_0.gguf`, into a local folder. Choose **Import from a folder**, type its absolute path (for example `/Volumes/Models`), then **Import models**. Import accepts regular files directly in that folder, checks their size and SHA-256, and reports imported, missing or mismatched files. Symbolic links are refused; copy the files into an ordinary local folder first. Allow space for the staged copy.

Models live in `~/vectorAIz/models`. Updates and uninstall preserve them. After verification, choose your document Folder to index; an empty field or missing folder is refused without changing an existing index. Opening vectorAIz again restores and focuses its existing window.

**If the app says your library needs re-indexing for the new search model.** Choose **Re-index**, confirm the prefilled source folder (or enter one), and wait for completion. Search and Ask become available after the new index is activated. An interrupted run resumes the next time you choose Re-index. Both indexes and old model files are kept; allow disk space for the new index as well as the old one. See [default pins](../phase0/default-pins.md#re-index-behaviour).
