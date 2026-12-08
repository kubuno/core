# kubuno-mobile-bench

A reproducible benchmark of the Kubuno mobile renderer (`kubuno-mobile-render`). It renders real `.kbview` screens
offscreen at a device resolution, through the renderer's public API (the code path the Android and iOS shells run),
and reports per screen and mode:

- frame time: median, p95, min (after a warm-up);
- allocations per frame (count, KiB) and the heap peak, from a counting global allocator;
- process memory: RSS / peak / private bytes (Windows), RSS / peak / PSS (Linux, Android), physical footprint and
  its peak (macOS, iOS);
- the frame as a PNG plus a pixel hash, so two runs (two commits, two OSes) compare byte for byte.

Modes: `nav` (screen change: parse, lay out, paint the whole frame), `repaint` (a state change that moves nothing,
e.g. a map pan: paint again), `type` (one key typed into a text field, on screens that name one).

## Core screens

```sh
cargo run --release -p kubuno-mobile-bench -- run --font arial.ttf --bold arialbd.ttf \
    --width 1080 --height 2340 --frames 30 --out pngs --json run.json --label "my run"
cargo run --release -p kubuno-mobile-bench -- compare pngs-before pngs-after
```

## Module screens (Maps, Drive, Mail, Photos)

The core never depends on a module, so the module screens are benched by a throw-away driver generated outside every
repository. Put the checkouts side by side (`git archive` copies of the modules are enough):

```sh
mkdir scratch && cd scratch
ln -s /path/to/core core            # the core worktree under test (a junction on Windows)
for m in maps drive mail photos; do mkdir $m; git -C /path/to/$m archive HEAD mobile | tar -x -C $m; done
git -C /path/to/maps archive HEAD common | tar -x -C maps     # kubuno-maps-core
bash core/mobile/common/kubuno-mobile-bench/make_driver.sh . driver
cd driver && cargo build --release
```

Then run `target/release/kubuno-mobile-bench-driver run ...` with the same options.

- **Android** (emulator or device): build with the NDK linker for the ABI (`--target x86_64-linux-android` or
  `aarch64-linux-android`, `CARGO_TARGET_<TRIPLE>_LINKER` and `CC_<triple>` pointing at the NDK clang), then
  `adb push` the binary and the fonts to `/data/local/tmp` and run it with `adb shell`.
- **iOS Simulator**: on the Mac, `cargo build --release --target aarch64-apple-ios-sim`, then
  `xcrun simctl spawn booted <binary> run ...` (a simulator process reads and writes the Mac's files).
- Use the same font files on every machine (e.g. one `arial.ttf` / `arialbd.ttf` pair): the output is then expected
  to be byte-identical across Windows, Linux and macOS on one CPU architecture.
