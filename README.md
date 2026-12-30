# zipdm

A free, open-source download manager for Windows and Apple Silicon Macs. Today it downloads HTTP and HTTPS links, one at a time or many at once, in 8 streams when the server allows it, and shows progress, speed and time left. A queue runs 3 files at once (adjustable) and can be stopped and started. The table lists downloads in queue order, top first; drag rows or use **Move up** and **Move down** to change it. Resuming a download by hand starts it straight away. The toolbar’s **Speed limit** button caps the total speed of all downloads, and can be changed while they run. **Add URL** shows a link's name, size and folder before you choose **Download now** or **Add to queue**, offers a link you have already copied, and asks before adding one twice. It can watch the clipboard for links, which is off unless you turn it on. Downloads are listed in a table where you can select several and stop, resume or delete them, and they survive quitting, a crash or a restart; finished ones stay listed until you delete or clear them. Deleting keeps a finished file unless you tick the box to move it to the Recycle Bin or Trash. Before continuing one, zipdm checks that the server still has the same file, by its size and its ETag or Last-Modified date; if it has changed, zipdm stops and asks whether to start over. If a link has expired or is refused, the download shows **Needs attention** and keeps what it has; give it a fresh one with **New link** and it carries on after the same check. A download is labelled "can't resume" when the server sends neither identifier or only sends a file from the start; zipdm warns before stopping one, and it starts from the beginning next time. If the connection drops or the computer sleeps, zipdm keeps retrying, with waits of up to 30 seconds, until you stop or delete the download. Closing the window leaves zipdm downloading from the Windows tray or the Mac menu bar; choose **Quit zipdm** there (or press Cmd+Q on a Mac) to stop it. It follows the system light or dark setting. Finished files are marked as from the internet, and the Details panel (the Details button or a double-click) shows a download's link, location and streams, and takes a pasted checksum to verify a finished file. A finished download has **Open** and **Show in folder**, and if zipdm isn't the window in front, a system notification says it has finished; downloads finishing together share one, and you can turn notifications off. Files are sorted by type into Music, Videos, Programs, Documents, Compressed and Other folders inside Downloads, unless you choose a folder for them; **Sorting** edits the types and folders, and the sidebar filters the list by category. zipdm never opens or runs a file unless you ask. The plan is in [issue #2](https://github.com/corbui317/zipdm/issues/2).

## Install

When a new version is out, zipdm asks before installing it.

### Windows

Run `zipdm_<version>_x64-setup.exe` from the [latest release](https://github.com/corbui317/zipdm/releases/latest). It installs for your own account and needs no admin rights. Early builds are unsigned, so Windows SmartScreen may warn you: choose **More info**, then **Run anyway**. Uninstalling leaves your downloads alone.

### Mac

Open `zipdm_<version>_aarch64.dmg` from the [latest release](https://github.com/corbui317/zipdm/releases/latest) and drag zipdm to Applications. It needs an Apple Silicon Mac. Apple hasn't notarized zipdm, so macOS blocks the first launch: try to open it, then go to **System Settings > Privacy & Security** and choose **Open Anyway**. macOS may also ask to let zipdm use your Downloads folder, and may ask again after an update.

## Layout

- `engine/`: all download logic, as a Rust library with no interface dependency.
- `src-tauri/` and `ui/`: the Tauri 2 window, a thin layer over the engine.

## Build

You need [Rust](https://rustup.rs) (stable), [Node.js](https://nodejs.org) 22 and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for your system (on Windows, the Microsoft C++ Build Tools and WebView2; on a Mac, the Xcode Command Line Tools).

```sh
npm ci
npm run tauri dev                    # run the app
npm run tauri build -- --no-bundle   # release build, in target/release
npm run tauri build                  # plus the Windows installer (bundle/nsis) or Mac disk image (bundle/dmg)
```

GitHub also builds both on every push, as the `zipdm-installer` and `zipdm-dmg` artifacts of the CI run.

## Release

Installed copies accept an update only if it's signed with the project's updater key. This is set up once:

1. `npm run tauri signer generate -- -w ~/.tauri/zipdm.key`, and choose a password.
2. Put the contents of `~/.tauri/zipdm.key.pub` in `plugins.updater.pubkey` in `src-tauri/tauri.conf.json`.
3. Add two repository secrets: `TAURI_SIGNING_PRIVATE_KEY` (the contents of `~/.tauri/zipdm.key`) and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.

Keep a backup of the key. Never commit it. Without it, installed copies can't be updated.

Then push a version tag, such as `git tag v0.2.0 && git push origin v0.2.0`. GitHub publishes the release with the installer, the disk image, the Mac update and the update manifest.

## Test

```sh
cargo test -p zipdm-engine   # engine only
cargo test --workspace       # everything; run `npm run build:ui` first
npm run test:ui              # interface logic (selection, file types); run `npm run build:ui` first
```

Engine tests use the engine's public interface against a local server (`engine/tests/server`) that can be told to misbehave. They never use the internet. One test runs several downloads through random kills, quits and network cuts at once; `ZIPDM_STRESS_RUNS=60` repeats it, and `ZIPDM_STRESS_SEED` repeats a failing run's choices. How speed is compared with Chrome, and the results, are in [docs/speed.md](docs/speed.md). GitHub builds and tests every push on Windows and macOS.

## Icons

The app icon is `src-tauri/icons/app.svg`; `app-mac.svg` is the same art with the macOS margin, so change both. `npx tauri icon <file.svg> -o <folder>` regenerates the sizes; copy over the ones already in `src-tauri/icons` (and `icons/mac`).

## Licence

[MIT](LICENSE)
