# zipdm

A free, open-source Windows download manager. Today it downloads a pasted HTTP or HTTPS link to your Downloads folder, in 8 streams when the server allows it, and shows progress, speed and time left. You can pause, resume and remove downloads, and unfinished ones survive quitting, a crash or a restart. Finished files are marked as from the internet, and you can paste a checksum to verify one. zipdm never opens or runs a file. The plan is in [issue #2](https://github.com/corbui317/zipdm/issues/2).

## Layout

- `engine/`: all download logic, as a Rust library with no interface dependency.
- `src-tauri/` and `ui/`: the Tauri 2 window, a thin layer over the engine.

## Build

You need [Rust](https://rustup.rs) (stable), [Node.js](https://nodejs.org) 22 and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for your system (on Windows, the Microsoft C++ Build Tools and WebView2).

```sh
npm ci
npm run tauri dev                    # run the app
npm run tauri build -- --no-bundle   # release build, in target/release
```

## Test

```sh
cargo test -p zipdm-engine   # engine only
cargo test --workspace       # everything; run `npm run build:ui` first
```

Engine tests use the engine's public interface against a local server (`engine/tests/server`) that can be told to misbehave. They never use the internet. GitHub builds and tests every push on Windows.

## Licence

[MIT](LICENSE)
