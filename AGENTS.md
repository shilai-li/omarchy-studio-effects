# AGENTS.md — omarchy-studio-effects

Maintenance notes for anyone (agent or human) editing this repo. User-facing
docs live in `README.md`; don't duplicate them here. This file is for what the
code cannot tell you: the measurements the design rests on, and why the obvious
approach is the wrong one.

## What it is

**Omarchy Studio Effects** — camera background blur and replacement, segmented
on the Intel NPU. Two halves in one repo, because the halves ship by different
routes:

| Half | What | Ships as |
|---|---|---|
| `studio-effects-daemon` | Rust. Reads a camera, segments, composites, writes a v4l2loopback device | PKGBUILD → package |
| `shilai_li.studio-effects` | QML bar widget. Toggles effects, picks one | `omarchy plugin add` |

They are one repo so there is one version and one issue tracker, but they are
**not** one artifact and the plugin must never assume the daemon is installed.

## Why the plugin cannot be the whole thing

From the plugin contract (`/usr/share/omarchy/shell/README.md`):

> The installer never runs plugin code, install hooks, or sudo — it only clones
> files, validates the manifest, and toggles enabled state over shell IPC.

`omarchy plugin add` clones QML and nothing else: no build, no binary, no
systemd unit, no udev rule. On top of that, a plugin runs *inside* the
`omarchy-shell` Quickshell process, which is the last place a 30 fps video
pipeline belongs. So the widget is a control surface over IPC and nothing more.

When the daemon is absent the widget says so, the way Recent Paths reports a
missing zoxide — an explicit "not installed" state, never an empty panel that
looks like a working one with no effects. And it offers the fix: see "The first
run", below.

## Layout

```
manifest.json            plugin manifest; barWidget.schema is empty, deliberately
BarWidget.qml            the bar glyph; owns the daemon conversation
Panel.qml                the preview, switches, effects and sliders; a read-out of the widget
Model.js                 pure logic: commands, reply parsing, glyphs
test/model-test.sh       unit tests for Model.js -- plain node, no compositor
models/*.onnx            model source. The IR beside it is built, not committed
tools/convert.py         ONNX -> static FP16 IR
tools/bench.py           per-device inference latency
tools/load.py            per-device CPU cost at a real 30 fps cadence
tools/cycles.py          the daemon's cycles per frame, which the clock cannot skew
daemon/src/main.rs       CLI, GStreamer wiring, per-stage timing
daemon/src/nv12.rs       the frame maths, and the tests that pin it
daemon/src/mask.rs       conditioning the model's output into an alpha
daemon/src/fill.rs       keeping the subject out of their own background blur
daemon/src/background.rs decoding a replacement background once
daemon/src/preview.rs    the JPEG the bar widget shows
daemon/src/segmenter.rs  device choice, model cache, one inference per frame
daemon/src/device.rs     resolving a v4l2 device by card label
daemon/src/camera.rs     what the camera offers, and which mode to open
daemon/src/framing.rs    where to crop so the subject stays centred
daemon/src/control.rs    the unix-socket control protocol and its state
daemon/src/bin/studio-effects.rs   the client that speaks it
daemon/examples/preview_cost.rs    how long the preview holds up the frame loop
daemon/examples/frame_cost.rs      each CPU stage of the frame loop, no camera needed
daemon/examples/devices.rs         every model on every device this machine has, compared
packaging/               systemd units, PKGBUILD, example config
packaging/setup.sh       terminal setup: verified release download or local source build
packaging/studio-effects-loopback-prepare   loads v4l2loopback without leaving its dummy device
test/setup-test.sh       the setup script's dry run and its refusals, no sudo
```

## Ground truth — read it, don't guess

| What | Path |
|---|---|
| Plugin contract, manifest schema, `kinds` table | `/usr/share/omarchy/shell/README.md` |
| Shell source / UI kit / theme singletons | `/usr/share/omarchy/shell/{,Ui/,Commons/}` |
| Manifest validator | `/usr/share/omarchy/bin/omarchy-plugin-validate` |
| Closest structural reference (bar widget + panel) | `~/.config/omarchy/plugins/shilai_li.recent-paths/` |
| The camera's existing relay | `/etc/v4l2-relayd.d/ipu7.conf`, `v4l2-relayd@ipu7.service` |
| NPU device permissions | `/usr/lib/udev/rules.d/10-intel-npu.rules` |

## The camera path already exists

Omarchy already relays this machine's MIPI camera through GStreamer into a
loopback, and that is the thing to chain onto, not replace:

```
ov08x40 → IPU7 hardware ISP → icamerasrc → [v4l2-relayd@ipu7] → /dev/video50
                                                                     │
                                                        studio-effects-daemon
                                                                     ↓
                                                              /dev/video51
```

`/dev/video50` is NV12 1920x1080@30, labelled "Hardware ISP Camera". The daemon
reads it and writes a second loopback that apps select by name.

**Do not put the effects inside `v4l2-relayd@ipu7.service` instead.** That unit
runs `DevicePolicy=closed` with no `DeviceAllow` for `char-accel`, so the NPU is
unreachable from inside it, plus `LimitNPROC=1` and `InaccessibleDirectories=/home`.
Making effects the *default* camera is a later feature, and it is a drop-in on
that unit plus a device rule — not a reason to start there.

## Measured, not assumed

Every number below is from this machine (Core Ultra X7 358H, Arc B390), 1080p30,
`tools/bench.py` and `gst-launch` wall time. Re-measure before trusting them on
other hardware.

Segmentation, 256x256 FP16 IR, one frame, `tools/bench.py`:

| device | compile (cold) | compile (cached) | mean | p99 |
|---|---|---|---|---|
| CPU | 90 ms | 47 ms | 0.79 ms | 1.07 ms |
| GPU | 1040 ms | 211 ms | 0.39 ms | 0.70 ms |
| NPU | 331 ms | **13 ms** | 0.65 ms | 0.83 ms |

Frame handling, per 1080p frame, CPU, `gst-launch` wall time:

| stage | cost |
|---|---|
| NV12 passthrough (floor) | 0.96 ms |
| NV12 → RGBA → NV12 | 5.84 ms |
| downscale to 256x256 RGB | 4.22 ms |
| blur via 1/8 down+upscale | 6.72 ms |

**Inference is not the bottleneck and never was.** It is under 1 ms against a
33 ms budget, and colour conversion costs six times the model. So optimise
conversions, not the network: staying in NV12 and compositing on the Y/UV planes
beats anything faster. A GPU composite path wins because sampling is free there,
not because the GPU infers quicker.

### What the NPU is actually for

Since every device clears 30 fps with room to spare, speed cannot be the reason
to pick one. The reason is what holding that cadence *costs*, `tools/load.py`:

| device | CPU per frame | as % of one core | NPU busy |
|---|---|---|---|
| CPU (1 thread) | 4.12 ms | 12.4% | — |
| GPU | 1.67 ms | 5.0% | — |
| NPU | 0.54 ms | **1.6%** | 2.0% |

The NPU costs about a seventh of the CPU it takes to do the same work on the
CPU, and a third of the GPU path — while leaving the GPU itself untouched for
the video call's encode and render. That is the whole pitch. Effects should be
something a laptop can leave on for an hour, not a reason to hear the fan.

Two honesty notes on that table, because both are easy to get wrong:

- **Watts were never measured.** RAPL's `energy_uj` is root-only on this kernel
  and the machine was on AC, so there is no battery-drain figure. CPU occupancy
  is a proxy — a good one, but if you ever get a real power number, put it here
  and delete this paragraph.
- **The CPU row is single-threaded on purpose.** At its defaults the CPU plugin
  spreads one 256x256 inference across all 16 threads and spin-waits between
  frames, charging **18.67 ms/frame — 56% of a core** — to buy latency that was
  already far inside budget. Quoting that against the NPU would inflate the
  NPU's advantage from 7x to 35x. Never benchmark the CPU plugin at defaults for
  a fixed-cadence workload; pass `INFERENCE_NUM_THREADS: 1` as `load.py` does.

### Every number here was measured on AC, and battery is a different machine

On battery with the balanced profile the governor drops to `powersave` and the
cores sit around 1.2 GHz. The CPU stages roughly double; the NPU barely moves:

| stage, 1080p, 2 blur passes | on AC | on battery |
|---|---|---|
| blur | 9.11 ms | 20.01 ms |
| blend | 1.89 ms | 4.65 ms |
| **inference (NPU)** | **0.90 ms** | **1.04 ms** |
| total | 10.48 ms (32%) | 26.21 ms (79%) |

That 2.2x on blur against 1.16x on inference is the clearest evidence for the
whole design: the part running on the NPU is nearly immune to the power limit
that halves everything on the CPU. It is why 720p was once the default -- on
battery, which is when a laptop is on a call, 1080p left little headroom and
1080p with framing had none (96%). The default is 1080p now, because the CPU
stages cost a fifth of what they did (see below) and the camera decides the
size; but that reasoning was about battery, and it has not been re-measured
there. A laptop on battery that runs warm is the first place to look, and
`WIDTH=1280` / `HEIGHT=720` in the config is the way back.

Re-measure on battery before believing any budget claim in this file. The table
above predates both rounds of blur work below; the 20 ms it shows is the thing
they were aimed at, and has not been measured on battery since.

### Count the frames; the camera may not be doing 30

In dim light this USB camera lengthens its exposure (`exposure_dynamic_framerate`
is on) and delivers 8-10 fps. A per-frame figure worked out from an assumed 30
is then wrong by that factor, and a percentage of a core is a third of what the
same work costs at 30. Count them: `--stats-every 10` prints a line per ten.

A slow camera also leaves the cores idle between frames, and the clock follows
the load. Making the capture thread cheaper made the frame loop *read* 40%
slower on the same pinned cores -- prep included, which had not changed -- and
the two builds matched again as soon as both captured at the same size. Compare
builds with the same capture work, or not at all.

Or compare them in cycles, which do not move with the clock. `tools/cycles.py`
counts them for the daemon and every thread it starts. It is what showed how
far CPU time understates a saving here: the rounds below halved the frame loop's
CPU time and the process total fell only 13%, because the capture thread's
unchanged decode read 60% dearer at the lower clock -- while in cycles the
whole process went from 66 M a frame to 33 at this machine's config, and from
51 M to 23 at the service default.

It counts **user space only** (`perf_event_paranoid` 2 allows nothing more),
so work moved into the kernel looks free. VA-API decode read as 43% fewer
cycles for the whole daemon and cost *more* CPU time -- see "Hardware MJPEG
decode is not the next step". When a change moves work into a driver, compare
CPU time, back to back, as well.

**A camera-free harness** gives repeatable numbers without the camera, the
light or the service: 90 frames of a wallpaper with sensor noise, encoded as
1080p MJPEG at quality 90, pushed into an `appsrc` ahead of the same
`decodebin` at 30 fps, and a synthetic head-and-shoulders mask in place of the
model's output so the fill and blend see a subject. It is not in the tree; it
was four small edits to `main.rs` in a scratch copy, run under
`tools/cycles.py` on E-cores 4-7. With it, at the service defaults (1080p,
matting, blur 20 x1), the whole process is about 46 M cycles a frame: half the
capture thread's MJPEG decode, a tenth inference and its input, the rest the
effects.

The timing line now carries what the stages cannot: the frame rate actually
delivered, and the whole process's CPU per frame over every thread --
`14.9 fps, 14.20 ms of CPU a frame over every thread` beside stages summing to
4.5 ms. The difference is the capture thread and the preview.

### What the daemon actually costs

`studio-effects-daemon`, per frame, USB camera, NPU, blur radius 12:

| resolution | prep | infer | blur | blend | total | of 33 ms |
|---|---|---|---|---|---|---|
| 1280x720 | 0.24 | 0.72 | 2.38 | 1.94 | **5.28 ms** | 16% |
| 1920x1080 | 0.20 | 0.85 | 4.07 | 1.94 | **7.06 ms** | 21% |

Measured before the second round below; `frame_cost` gives today's figures.

That is the frame loop alone, which is all the timing line times. A USB camera
also has to be decoded, on GStreamer's capture thread, from MJPEG, on the CPU:
3.5 ms a frame at 720p and 5.2 at 1080p, as much again as the table. It is a
budget for latency, not for CPU -- see "Ask the camera for the size you want".

1080p30 fits with room to spare. It did not at first -- the first working
version landed on 33.28 ms, exactly the budget -- and the 4.7x that closed the
gap came entirely from how the pixels are walked, not from the model or the
device:

| | before | after | what changed |
|---|---|---|---|
| blend @1080p | 17.11 ms | 1.94 ms | separable integer mask upscale |
| blur @1080p | 15.15 ms | 4.07 ms | reciprocal multiply, row-major vertical pass |
| mask prepare @1080p | 0.87 ms | 0.30 ms | quantise 256x256 once, stretch in integers |

The prepare row is an isolated walk of `MaskUpscaler::prepare`, not a full
pipeline re-time: the daemon was holding the camera when this was measured, so
the 1.94 ms blend figure above still includes the old prepare. Re-time the
daemon and fold it in.

**Blend.** The mask arrives at 256x256 and the frame is 2M pixels, so the naive
version sampled it bilinearly per pixel: four float loads and half a dozen float
ops, two million times. Separating the axes moves that work off the per-pixel
path -- one horizontal pass over 256 rows (491k operations), then two byte loads
and an integer lerp per pixel.

The remaining float work in that horizontal pass was converting every sample at
output width: two `clamp * 255` per column, 256 rows, 655k conversions at 720p
for a source that is 65k values. Quantising the mask to bytes once, then
stretching with the integer lerp the pass already used, is the same arithmetic
(the test pins that) and drops prepare from 0.59 ms to 0.22 ms at 720p, 0.87 ms
to 0.30 ms at 1080p.

**Blur.** Two ordinary-looking lines were most of the cost. The window average
was an integer divide, four million times, by a divisor that never changes; it
is a reciprocal multiply now. And the vertical pass walked a column at a time,
which is how a separable blur reads naturally and touches one byte from each of
`h` cache lines. Carrying a running sum per column turns it into sequential row
scans.

None of this touched the model, and neither should the next round: at 1080p the
model is 0.85 ms of 7.06.

### A second round, for the same bytes

`examples/frame_cost.rs`, pinned to a P-core, the package's build flags. The
example uses nothing the commit before it lacked, so "before" is the same
command run there:

| ms per frame | 720p, blur 12 x2 | | 1080p → 720p, blur 108 x3 | |
|---|---|---|---|---|
| | before | after | before | after |
| resample | -- | -- | 1.79 | 1.12 |
| blur | 3.41 | 2.62 | 5.30 | 4.03 |
| blend, with prepare | 1.58 | 0.63 | 1.57 | 0.63 |
| **CPU stages** | **5.19** | **3.44** | **8.83** | **5.94** |

On an E-core the ratios are larger: 1.6x on the blur, 4x on the blend. Every
change produces the bytes the old code did, and each has a test holding it to
the version it replaced (`blur_is_what_it_was`, `blending_is_what_it_was`,
`resampling_is_what_it_was`). What changed is what the compiler can do:

- **The blend in u16.** Every intermediate fits in 16 bits. The package builds
  for baseline x86-64, which has no 32-bit lane multiply, so the u32 version was
  being emulated; 16-bit lanes are native, and twice as many per instruction.
- **The blur's clamps only where they bite.** Keeping the window inside the row
  was a clamp at both ends on every pixel; only the first and last `r + 1` need
  one. The vertical pass also walked its sums twice a row, and its average is
  u32 now, which is exact for any window under 65,793.
- **The resample vertical first.** Bilinear is the same polynomial whichever
  axis goes first, and neither rounds in between: mixing the two source rows as
  one contiguous run vectorises, and leaves two loads a pixel for the
  horizontal half instead of four.

The horizontal blur pass is now most of the blur, and it is a running sum -- a
chain of dependent adds no compiler can widen. Fewer pixels is the lever left.

### Fewer pixels: the blur at half or quarter size

A box blur costs the same at any radius, so a wide blur at full size is paying
to compute detail it then averages away. `nv12::Blur` shrinks the frame by 2x2
averages, blurs that, and stretches it back with a fixed 3:1 lerp -- at half
size from radius 10, quarter from 48, full size below. Same example, same core:

| ms per frame | blur, full size | blur, as run | CPU stages |
|---|---|---|---|
| 720p, blur 12 x2 (half) | 2.60 | 0.95 | 1.77 |
| 1080p → 720p, blur 108 x3 (quarter) | 4.02 | 0.64 | 2.57 |
| 1080p, blur 12 x2 (half) | 5.78 | 2.16 | 3.64 |

Against the full-size blur, on a photograph and on a synthetic 720p room, every
pixel stays within 4 levels at 49 dB PSNR or better, and
`reduced_blur_stays_close_to_full_size` holds that. The thresholds are where
that stops being true: half size at radius 8 reached 5 levels in chroma, and
quarter size at radius 12 reached 9, because the shrink and the stretch add a
little softening of their own that only a wide blur hides. A flat colour comes
back exactly -- `(4v + 2) >> 2` and `(16v + 8) >> 4` are both `v` -- so this
cannot bring back the 199-for-200 darkening below.

Only factors both planes divide into exactly are used, so the stretch lands on
every row and column; anything else keeps the full-size blur.

### AVX2, without giving up the CPUs that lack it

The package builds for baseline x86-64, as Arch packages do, so the compiler
may assume SSE2 and nothing newer: lanes half as wide as this machine's. Built
for x86-64-v3 the CPU stages drop another 0.4-0.7 ms a frame -- and the binary
dies with SIGILL on any CPU from before 2013, which is not a trade a camera
effect gets to make. So the hot functions are compiled twice, by the
`dispatch!` macro in `nv12.rs`, and pick their copy at run time. It matches the
whole-program x86-64-v3 build within noise:

| ms per frame, `frame_cost` | P-core | E-core |
|---|---|---|
| 720p, blur 12 x2 | 1.77 → **1.11** | 2.28 → **1.80** |
| 1080p → 720p, blur 108 x3 | 2.57 → **1.98** | 3.59 → **3.09** |

Against the morning these rounds started, that is 5.19 → 1.11 at the default
and 8.83 → 1.98 for the 1080p-capture config.

The rule that keeps it honest: **a dispatched body may only call
`#[inline(always)]` code.** Whatever the compiler declines to inline is
compiled once, for the baseline, and the AVX2 copy merely calls it -- nothing
fails, the speed just quietly goes. The resample originally stayed undispatched
because auto-vectorisation could not widen its gather; it now uses explicit
AVX2 `vpgatherdd` over a padded `column_mix` (see below).

On an AVX2 machine the tests would only ever run the AVX2 copies, so
`the_avx2_and_baseline_copies_agree` forces the baseline ones as well and
compares the bytes.

### Both hot loops have reference tests

`cargo test` checks the fast paths against slow obvious ones -- a float bilinear
sampler for the upscaler, a naive nested-loop box blur for the blur. They exist
because these two functions were rewritten for speed after being verified only
by looking at a webcam, and a webcam cannot tell you about a bias of one level.

It caught one immediately. `(1 << 24) / 11` truncates, so a flat plane of 200
blurred to 199: every still background darkened by a level the moment effects
came on, uniformly enough that no one would see it and call it a bug. Both
roundings in `box_blur` are load-bearing for that reason.

It missed a bigger one, because every test handed it one channel. The chroma
plane is U and V interleaved, and `main.rs` passed it to `box_blur` as if it
were a row of one thing, so each U was averaged with the Vs beside it: a red
wall (U,V 90,240) came out 159,171, skin tones nearly grey, every coloured
background pulled toward magenta-grey. On a webcam that reads as the blur being
a bit washed out, which nobody files. `box_blur_uv` keeps the two apart, at
0.08 ms a pass over the version that mixed them at 720p, and
`chroma_blur_keeps_u_and_v_apart` feeds it a colour rather than a grey.

Note that a snapshot showing everything blurred is usually not a fault. The
model wants a person filling a reasonable part of the frame; with the subject
small or far the mask is legitimately near-empty and the whole frame blurs. Reach
for the tests before the pipeline.

There is also real quality headroom: 256x256 MediaPipe is the cheap end of the
model range, and the budget would carry something much better. Do not spend it
on a bigger model until the composite is off the CPU.

A few CPU leftovers were measured and left alone, because they do not move the
needle once LLVM has seen them:

- `blend_*`'s `/ 255` is already a multiply at `opt-level=3`. A hand-written
  reciprocal is 5% at the compiler's default CPU, and changes mid-alpha by a
  level.
- Reusing `box_blur`'s per-call `Vec<u32>` column sums is ~1%.
- Blurring at half resolution was measured here once as not cheaper, "the scale
  costs what the smaller box saves". That was with the general crop-anywhere
  resampler doing both scalings. With fixed factors it is 2.7x cheaper at the
  default radius -- see "Fewer pixels" above. The scaling has to be cheap, not
  absent.

After both rounds the frame loop's CPU stages are under 2 ms at the default and
2.6 at this machine's 1080p-capture config, and the largest CPU cost left is
not in the frame loop at all: it is the capture thread decoding the camera's
MJPEG, 3.5 ms a frame at 720p. A GPU composite would still make sampling free,
but it now saves about 2 ms rather than 10.

## Invariants

**Smoothness is extra passes on screen, total passes on the wire.** The panel
displays `passes - 1`, so zero still applies one blur pass. Commands, saved
settings, and the config keep their existing 1-3 total-pass values. Only the
display is offset; stepping and clamping use the daemon's range, so an old
saved setting keeps the same image after a widget update.

**Three models, and the NPU's spare capacity pays for the heavier two.**
`segmentation` is MediaPipe selfie segmentation at 256x256; `matting` is
RobustVideoMatting at 640x352 (upgraded from 512x288 once the blur/fill
optimizations below opened ~4 ms of frame headroom), a true alpha matte with
recurrent state so hair reads as hair and edges hold still instead of
shimmering; `ppmatting` is PP-MattingV2 (STDC1 human portrait matting,
Apache-2.0) at its trained 512x512, a sharper single-frame matte that runs even
faster on the NPU (14.2 ms median) at the cost of higher edge shimmer and no
OpenVINO GPU support (see below). The grids differ, so nothing downstream may
assume one: the segmenter reads every shape from the IR and reports it as
`Segmenter::size`, and the upscaler, the mask filter, the subject box and the
framing are sized from that -- and rebuilt when the model is switched.

**Matting moved from 256x256 to 512x288, then to 640x352.** At 256x256 its
`downsample_ratio` of 0.5 left the encoder 128x128: a finger was two or three
pixels wide, and a waving hand came out as a blob that was blurred half the
time. At 512x288 (encoder 256x144) fingers came out one by one; at 640x352
(encoder 320x176, 56% more encoder pixels, refiner 640x352) collars and head
edges sharpen further. Measured on this NPU (OpenVINO 2026.5.1, 30 fps cadence,
real 1080p dim-room frames):

| model | input | IR size | NPU median (p95) | GPU median | raw edge jitter | notes |
|---|---|---:|---:|---:|---:|---|
| RVM MobileNetV3 | 512x288 (r=0.5) | 8.3 MB | 16.0 ms (17.3) | 3.2 ms | 0.078 | previous default |
| **RVM MobileNetV3** | **640x352 (r=0.5)** | **8.3 MB** | **18.7 ms (20.1)** | **4.3 ms** | **0.082** | **default `matting`** |
| RVM MobileNetV3 | 768x432 (r=0.375) | 8.3 MB | 17.1 ms (19.7) | 5.0 ms | 0.079 | |
| **PP-MattingV2 (FP32)** | **512x512** | **36.6 MB** | **14.2 ms (14.7)** | *SIGABRT* | **0.178** | **optional `ppmatting`; sharper stills, FP16 overflows to NaN** |
| PP-MattingV2 (FP32) | 640x352 | 36.6 MB | 12.9 ms (13.3) | *SIGABRT* | 0.204 | |
| MODNet | 512x288 | 13.8 MB | 17.9 ms (20.2) | 8.0 ms | 0.351 | dropped jacket & hair in dim light |
| RMBG-1.4 | 1024x1024 | 89.2 MB | 41.6 ms (43.5) | — | 0.232 | clean mask, misses 30 fps; broken at 512x288 |
| BiRefNet_lite | 1024x1024 | 114.5 MB | timeout >120s | — | — | hardcoded 1024x1024, unusable on NPU |

**PP-MattingV2 needs FP32 IR and is NPU/CPU only.** Compressing its weights to
FP16 (`compress_to_fp16=True`) overflows inside its decoder and outputs `NaN`
on Intel NPU, so `tools/convert.py` keeps FP32 weights. OpenVINO 2026.5.1's GPU
plugin aborts (`SIGABRT` in `kernel_selector::Tensor::DataTensor`) compiling
it; on NPU machines the NPU wins first, and on GPU-only machines `matting`
(RVM) stays the default. **The CPU fallback is still the casualty for matting**:
a machine without an NPU or GPU plugin should use `MODEL=segmentation`.

**The blur is of the background only, or the subject glows into it.**
Blurring the whole frame and pasting the sharp subject back smears the subject
into the blur around them: a skin-coloured glow round a hand, a dark one round
hair, as wide as the radius. That halo, not the model, was the visible gap to a
commercial call's blur. `fill.rs` replaces the subject with an estimate of the
background behind them (block averages of the background, blurred and
normalised in floats) on each plane **after the blur has shrunk it and before
it is blurred**, through a hook in `nv12::Blur::apply_filled`. Three things are
not the obvious way round:

- **Not a normalised blur.** Dividing a blur of the weighted frame by a blur of
  the weights is the textbook version, and in the u8 blur that division
  amplifies rounding wherever background is scarce -- a gap between fingers
  posterises. The fill's division happens on the coarse estimate in floats,
  and only stands in for pixels the subject covers.
- **On the shrunken plane.** Done at full size it cost 3.2 ms a frame at 1080p.
  On the plane the blur actually works at it was 0.61 ms at radius 72 (1/4
  size) and 1.49 ms at radius 20 (1/2 size), `frame_cost`, P-core; see "Half
  the fill" below for what it costs now. Below radius
  10 the blur runs at full size and there is no fill: the glow is then
  narrower than the mask's own soft edge.
- **Weights are `(1 - alpha)^2`.** Linear weights let the soft band at the
  silhouette -- most of a motion-blurred hand's edge -- into the estimate, and
  bring back a faint glow.

Live at 1080p30 with blur 72 x3, the blur stage went from 1.4 to 2.3 ms and the
process from 14.4 to 15.3 ms of CPU a frame, still at 30.1 fps. Those runs
loaded the installed 256x256 matting model by mistake (see below); the fill's
cost does not depend on the model, the inference figures in them do.
`blurring_with_the_fill_leaves_no_glow` holds a pixel beside a bright subject
to within 3 levels of the background, where the plain blur leaves it 40+ brighter.

**Half the fill, and nothing done where nobody is.** At radius 20 the fill cost
nearly twice the blur it serves. Four changes later the whole process is 39 M
cycles a frame against 46.8 at the service defaults in the camera-free harness
above (36.4 against 42.3 at blur 72 x3, 30.0 against 35.5 replacing), with every
output byte as it was. On the real USB camera (1080p30 MJPEG, NPU matting,
publishing to Studio Camera, E-cores 4-7, AC) it is 54.0 M against 45.8 at
blur 20 -- 16.5 to 14.5 ms of CPU a frame, 50% of a core to 43.5% -- 50.0
against 44.1 at blur 72 x3, and 42.7 against 37.6 replacing, all at 30.1 fps:

| | before | after | held by |
|---|---|---|---|
| fill, 1080p r20, P-core | 1.83 ms | 0.94 | `the_fill_is_what_it_was` |
| mask upscale | 0.43 ms | 0.15 | `blending_a_sparse_mask_is_what_it_was` |
| blend | 0.25 ms | 0.09 | the same |
| model input, matting | 0.40 ms | 0.16 | `model_input_is_what_it_was` |

- The fill takes the frame upscaler's quantised mask instead of converting the
  floats again, and its block sums are integers -- exact, because the float
  sums were exact integers too.
- `MaskUpscaler` keeps, per band row, the columns that can be non-zero. A row
  of the mask with nobody in it stretches to nothing and blends to nothing, so
  the upscaler, the fill and both blends work only between the first and last
  subject column. Their savings assume a subject covering about a quarter of
  the frame; one who fills it saves less. Columns the last frame wrote and
  this one does not are cleared, and a re-aim clears the whole band.
- The model input reads a column table worked out once per frame instead of a
  division per pixel, into row runs a loop can widen.
- The camera's buffer is the sharp frame. It used to be copied into one, and
  that into the output for the blur to overwrite: the blur now reads it
  (`Blur::apply_filled_from`) and the blends take its stride. Only `none`, and
  `replace` before its image is decoded, still copy.

**Output passthrough, zero-copy NPU tensors, and AVX2 across the remaining hot
loops.** Measured on the real USB camera (`1920x1080@30` MJPEG, NPU matting,
publishing to Studio Camera, `blur 30 x3`, E-cores 4-7 under `powersave` at
~1.3 GHz) with `tools/cycles.py` and `/proc/<pid>/task/*/stat`, and on
`examples/frame_cost` pinned to a P-core (CPU 2) and an E-core (CPU 4):

- **Output `videoconvert` must stay in passthrough.** The output `appsrc` used
  to fix `caps=video/x-raw,format=NV12,width=...,height=...,framerate=...` with
  no `colorimetry`. At 1080p GStreamer inferred BT.709 (`matrix=3`) on `appsrc`
  while `v4l2sink` fixated to `2:4:7:1` (BT.601, `matrix=4`), disabling
  passthrough (`set passthrough 0`) and running an unintended full-frame
  `NV12 -> AYUV -> 3x4 color matrix -> Bayer dither -> NV12` conversion on
  every frame: **29.8% of a core (9.93 ms/frame)** on the `src:src` thread
  alone. Propagating the camera's `colorimetry` and `chroma-site` from the
  first frame's caps puts `videoconvert` into `passthrough = 1` (dropping
  `src:src` to **1.6% / 0.53 ms/frame**, and total daemon cycles from **89.8 M**
  to **43.3 M cycles/frame**), while keeping `videoconvert` in the pipeline if
  a downstream reader ever locks a non-NV12 format. Output buffers are also
  recycled from a `gst::BufferPool` instead of allocating 3.1 MB per frame, and
  input caps are parsed only on change.
- **Plugin-owned NPU tensors and fused mask filtering.** `Segmenter` now borrows
  the `InferRequest`'s own input, output, and recurrent state tensors once
  instead of allocating host `Tensor::new` buffers and calling `set_tensor` on
  every frame (`examples/devices`: matting NPU host CPU **0.3 ms/frame** at 30
  fps; `copy_and_set` vs `plugin_owned` on NPU: 1.15 → 0.35-0.65 ms CPU and
  13.38 → 12.63 ms wall). `infer_into` writes the mask directly into the frame
  loop's buffer instead of double-copying 576 KB, and `MaskFilter` runs in one
  fused AVX2-dispatched pass with no `scratch` buffer.
- **AVX2 across `blur`, `halve`/`double`, `fill`, `Resampler`, `MaskUpscaler`,
  and `tint`**, plus `lto = "thin"` / `codegen-units = 1` in
  `daemon/Cargo.toml`:
  - `box_blur` / `box_blur_uv` transpose 8x8-byte tiles across 8 rows under
    AVX2 so all 8 horizontal running sums and reciprocal multiplies execute in
    one YMM register with contiguous 8-byte loads and stores, and `Blur` reuses
    its vertical `col_sums` buffer. `halve` (`C == 1`) uses `vpmaddubsw`, and
    `double` interleaves 32 output bytes per iteration in AVX2.
  - `Fill` runs under `dispatch!`, skips writing `keeps` outside each row's
    subject span, accumulates pure-background blocks without reading `keeps`,
    runs `keep` and `mix` branchlessly in `u16`, reuses `box_sums`, and calls
    `MaskUpscaler::prepare_quantized` without copying the quantized mask.
  - `Resampler` pre-subtracts `lo` in `aim()`, appends one duplicate sample to
    `column_mix` so `x_next` is always `x_off + 1`, and gathers 8 adjacent pairs
    per instruction with AVX2 `_mm256_i32gather_epi32`.
  - Every dispatched path keeps exact bit-for-bit output and is pinned against
    its baseline copy in `the_avx2_and_baseline_copies_agree` and the existing
    reference tests (`blur_is_what_it_was`, `the_fill_is_what_it_was`,
    `resampling_is_what_it_was`, `blending_a_sparse_mask_is_what_it_was`).

| `frame_cost`, ms/frame (P-core / E-core) | before | after |
|---|---|---|
| 1080p, blur 20 x1 (blur / fill / total) | 0.96 / 1.02 / **2.49** (E: 1.71 / 1.48 / **3.88**) | 0.59 / 0.54 / **1.62** (E: 0.89 / 0.87 / **2.44**) |
| 1080p, blur 30 x3 (blur / fill / total) | 2.10 / 1.00 / **3.66** (E: 3.25 / 1.50 / **5.44**) | 1.36 / 0.36 / **2.25** (E: 1.73 / 0.87 / **3.27**) |
| 1080p, blur 72 x3 (blur / fill / total) | 0.90 / 0.47 / **1.87** | 0.59 / 0.32 / **1.39** |
| 720p, blur 12 x2 (blur / fill / total) | 0.68 / 0.50 / **1.49** | 0.38 / 0.28 / **0.95** |
| 1080p → 720p, blur 108 x3 (resample / total) | 1.33 / **2.27** (E: 1.85 / **3.28**) | 0.45 / **1.15** (E: 1.10 / **2.18**) |

Live on the USB camera (`1920x1080@30` MJPEG, NPU matting, Studio Camera,
`blur 30 x3`, E-cores 4-7, `tools/cycles.py 8`): **89.8 M → 34.7 M cycles/frame**
(-61.4%) and **269.4 M → 107.1 M instructions/frame** (-60.2%); per-thread CPU
at 30 fps dropped from `src:src` 29.8% + `studio-effects-` 32.4% (62.2%
excluding libjpeg-turbo) to `src:src` 1.6% + `studio-effects-` 18.8% (20.4%
excluding libjpeg-turbo; 68.0% total with `camera:src` at 47.6%), with live
frame-loop `blur` down from ~8.5 ms to ~4.5 ms.

**Inference latency has a floor of about 12 ms on this NPU.** None of
`PERFORMANCE_HINT=LATENCY`, `NPU_TURBO`, `MODEL_PRIORITY` or an f16 precision
hint moved it reliably at a 30 fps cadence -- runs alternated between about 13
and 20-24 ms whatever was set, which looks like the NPU's own power states.
Dropping RVM's unused `fgr` output (`tools/convert.py`) saved at most half a
millisecond, inside that noise. The GPU does the same model in about 4 ms at
3.2 ms of CPU a frame against the NPU's 0.75: that is the trade if latency ever
matters more than the CPU, and it is a device choice, not a quality one.

**A model path loads that file.** `--model` takes a bare name or a path, and
the daemon used to reduce a path to its bare name -- which `resolve_model` then
looked up among the *installed* models first. Pointing the service at a
checkout's `models/matting.xml` therefore ran the packaged `matting.xml`, an
older 256x256 one, with nothing logged to say so; a day of live comparisons
measured the installed model against itself. A path now loads exactly that
file and wins over a remembered model. Check `studio-effects status`: `model`
is the full path when one was given.

**A recurrent model gets smoothing that adapts to motion.** `MASK_SMOOTHING`
blends each mask with the last, which steadies segmentation's edges. On RVM it
trailed four or five stepped copies of a waving hand's edge behind it -- the
hand's current position half covered and the room beside it half sharp. Taking
it away entirely was the first fix and it was wrong the other way: still edges
shimmered, reported as "the edge is moving". On the recorded clip a still
head's outline moved 0.028 a frame (p95 0.21) with none, against 0.024 (p95
0.14) for the old 256x256 build with the plain blend. RVM's own memory is not
enough. `MaskFilter::motion_adaptive` keeps up to 0.95 of the last frame,
scaled down by how much each pixel changed and gone at a change of 0.7: jitter
is a small change, a hand a large one.

**And it smooths before the curve, not after.** Smoothing the steepened mask
left faint outlines of a moving hand behind it -- an edge pixel fading from 0.3
to 0 is a small change, so it was held, an echo of every edge the hand had
crossed, and it read as the edge moving. Smoothing the raw probability and
steepening afterwards sends those values to 0. On the clip, MobileNetV3:

| | still-edge jitter (p95) | faint echoes left of the head |
|---|---|---|
| no smoothing | 0.028 (0.21) | 0.4% of pixels |
| smoothed after the curve | 0.019 (0.074) | 1.8% |
| **smoothed before the curve** | **0.015** (0.078) | **0.3%** |

and the moving hand lags 0.003 where the plain 0.5 blend lagged 0.035. The
measuring script fed every variant the same raw model output; jitter is mean
absolute frame-to-frame change on the silhouette band, right half of the frame.
`motion_adaptive_leaves_no_echo_of_a_passing_edge` fails the other way round.

**RVM ResNet-50 was tried and not taken.** Same release, 7x the parameters
(53.7 MB as FP16 IR against 7.5). On this NPU at a 30 fps cadence it cost the
same as MobileNetV3 -- 13-19 ms against 12-18 across rounds, 0.9 ms of CPU a
frame either way -- so speed was not the reason. On the clip its still edges
were a little steadier (jitter 0.013 against 0.015), but its moving hand came
out softer, and both missed a hand passing in front of the shirt even in their
raw output. Not worth a seven-fold download. Windows Studio Effects, the
comparison people make, also runs on the NPU, not the GPU; per Microsoft it is
a proprietary model that can segment from a higher resolution than it outputs.

The model is switched live, not only at startup: the frame loop compares the
requested name against the loaded one each pass and reloads on a change, keeping
the old segmenter until the new one has compiled. A load that fails puts the old
name back in the settings rather than leaving the panel showing a model that is
not running. Which names exist is a directory scan -- installed models first,
and the checkout's only when nothing is installed, never merged, or a working
tree's half-converted leftovers become entries the panel offers.

Getting RVM onto the NPU needed two things, and both failures looked like the
model being unsuitable rather than the export being wrong. Its
`downsample_ratio` is a runtime input, so the sizes inside its encoder depend on
a value the compiler cannot see and the NPU refuses the whole model, reporting a
dimension of -9223372036854775808 -- OpenVINO's marker for "dynamic".
`tools/convert.py` freezes it. Its recurrent states have no declared size, so
they are discovered by one CPU run and pinned.

**Zero the recurrent state tensors.** `Tensor::new` returns uninitialised
memory, and in a recurrent model whatever is in it is fed back as the next
frame's input forever: one NaN on the first frame and the model returns NaN for
the life of the daemon. It presents as a mask of zero -- every frame blurred,
subject included -- with nothing logged and no error. The comment claiming the
states start at zero was there before the code that made it true.

**Swap the model before writing the frame into it, not after.** The loop wrote
the camera into `seg`, then replaced `seg`, then inferred -- so the swap frame
segmented the new segmenter's unwritten input tensor, which is `Tensor::new`'s
uninitialised memory. On `segmentation` that is one bad frame. On `matting` it
is every frame after, because the garbage becomes the recurrent state and is fed
back forever, and the only cure is a restart: switching models looked like it
did nothing until the camera was turned off and on. Same failure as the
un-zeroed recurrent state, one call site along. Anything holding a borrow of the
segmenter's buffers has to be re-done after a swap.

**Static shapes, cached blobs.** The NPU plugin compiles only static shapes, and
a first compile costs seconds (a second on the GPU already). `tools/convert.py`
pins the batch at conversion time rather than reshaping at load, and the daemon
must set `CACHE_DIR` so a restart is not a stall.

**Device is a fallback chain, never an assertion.** NPU → GPU → CPU, decided at
startup from what `Core.available_devices` actually reports. A missing NPU is a
quieter machine, not a broken one — and it is missing more often than you would
think, because the driver's udev rule puts `/dev/accel/*` in group `render` and
a user is not in `render` by default. The failure is silent: OpenVINO reports
`available_devices` without `NPU` rather than raising a permission error, so the
daemon must say "no NPU, using GPU" out loud instead of quietly degrading.

Being listed is not being usable, so the chain is walked, not just consulted:
`Segmenter::new` tries each device in turn and moves on when one refuses the
model, saying why. A device asked for by name (`--device NPU`) is the only
candidate, so a benchmark cannot quietly measure another one.

**A compiler that aborts cannot be caught, so it leaves a note first.** Handing
the NPU a model with a dynamic shape does not return an error: its compiler dies
with `LLVM ERROR: Failed to infer result type(s)` and takes the process with it,
exit 134. The shipped models are static and do not do this, but an older driver
might, and under systemd that is a restart loop with the camera gone. So
compiling writes `compiling-<DEVICE>` beside the saved settings and removes it
afterwards; one still there at the next start means that device did not come
back, and it is skipped -- once, and never when it is the last candidate. The
start after tries it again, so a driver that has since been fixed is not written
off. Reproduce it with the raw `models/selfie_segmentation.onnx`: the first
start aborts, the second runs on the GPU, the third aborts again.

`examples/devices.rs` runs both models on every device and compares each mask
against the CPU's on the same frame -- give it a real one, since a synthetic
scene has nobody in it and every mask is zero. On this machine the NPU and GPU
differ from the CPU by at most 0.026 in any pixel and 0.0001 on average, so a
machine without an NPU gets the same picture, not merely a picture.

**The CPU fallback is held to the threads it needs, and measures to find out.**
Most machines are not this one. A 2017 laptop with an i5-8250U (4 cores, 8
threads, no NPU, no GPU plugin installed) ran the whole thing on the CPU, which
is the fallback working as designed -- and, until it was measured, at several
times the cost it needed. The CPU plugin at its defaults spreads one 256x256
inference across every thread and spins them between frames, which is the
18.67 ms / 56% of a core the "CPU row is single-threaded on purpose" note above
warns about when *benchmarking*; the daemon was doing it for real. Per frame, at
a 30 fps cadence, on that i5:

| model | threads | latency | CPU per frame | of a core |
|---|---|---|---|---|
| segmentation | default (all) | 2.2 ms | 10.7 ms | 32% |
| segmentation | **1** | 4.2 ms | **4.2 ms** | **12%** |
| segmentation | 2 | 2.9 ms | 6.4 ms | 19% |
| matting | default (all) | 9.4 ms | 37.0 ms | **111%** |
| matting | 1 | 42 ms, misses 30 fps | 22.7 ms | 54% |
| matting | **2** | 17.7 ms | **26.8 ms** | **80%** |
| matting | 4 | 15.8 ms | 37.1 ms | 111% |

Each thread added buys less latency than the last and costs a whole thread of
spinning, so the cheap count is the fewest that keeps up. `segmenter.rs` therefore
times a few inferences at 1, 2 and 4 threads (and every thread, as a last resort
on a bigger machine) and keeps the first that fits 20 ms -- 60% of a 30 fps frame,
the rest being the camera's decode, the blur and the blend. A CPU too slow for
that runs on whichever count was fastest. The choice is remembered per model for
the run, so flipping models in the panel does not stall the frame loop. It
chose 1 thread for segmentation and 2 for matting on that i5, which is what the
table says by hand, and 4.0 and 26.1 ms of CPU per frame in `examples/devices.rs`.

Two things to remember. A fixed thread count would have been wrong somewhere:
matting needs two here and one is enough on a Core Ultra, which is why it
measures. And the number to read is CPU per frame, not latency -- every device
here clears 30 fps, and what separates them is what holding it costs (the NPU's
0.4 ms against the CPU's 13, for matting, on this machine). `examples/devices.rs`
prints it for every device.

**NPU access is a permissions question, not a group question.** An earlier note
here said the shipped unit should set `SupplementaryGroups=render`. That was
wrong twice over, and the correction is worth keeping because the symptom --
"the daemon says it fell back to the GPU" -- looks exactly like a bug in device
selection, which is the one place it is not.

`SupplementaryGroups=` does not work in a **user** unit at all: changing
credentials needs privilege the per-user systemd manager does not have. And the
daemon is a user service by design, because it reads the user's camera and
follows their session.

What actually governs access is the mode on `/dev/accel/accel0`, and two udev
rules disagree about it. Intel's `10-intel-npu.rules` asks for `GROUP="render",
MODE="0660"`; systemd's `50-udev-default.rules` asks for `MODE="0666"`, sorts
later, and wins. So on a current Arch/Omarchy system the NPU is world-accessible
and no group is involved -- verified by running the daemon under `systemd --user`
with no special credentials, where it reports `segmenting on NPU`.

Do not lean on that either. If a system does end up at 0660, the fix is to join
`render` **and reboot**, and the reboot is the part everyone skips. Supplementary
groups are fixed when a process is created; every terminal descends from the
long-lived `systemd --user` manager; logging out does not restart it (`Linger=no`
only stops it once *every* session closes) and `daemon-reexec` does not refresh
it. A user can join `render`, log out, log back in, and still have no NPU
anywhere. Measured both ways: with access `npu_busy_time_us` climbed 54463 us
over nine seconds; without it, zero, and the daemon announced its fallback
exactly as designed.

**Off means the camera is released, not that compositing stopped.** `effect
none` is not an off switch: the daemon still holds the camera open, so the
recording light stays lit, nothing else can open the real camera, and every
frame is still captured. The widget's on/off starts and stops
`studio-effects.service` itself, and the unit is deliberately not enabled at
boot.

This is why the two units are separate, and the split has to stay that way.
`studio-effects-loopback.service` keeps "Studio Camera" present at all times so
an app can select it once and keep that selection, while the daemon behind it
comes and goes. Merging them would mean either a camera that vanishes from
every app's picker when effects are off, or a camera held open all day.

**Installing the package creates the device.** Studio Camera is a v4l2loopback
device, making one needs root, and a user service cannot -- so the daemon can
only write to it if something with root has already made it. That used to be a
step in the README after `makepkg -si`, and a fresh install that skipped it got
a daemon that exited with "no video device is called Studio Camera", which the
widget can only report as "not answering". `packaging/omarchy-studio-effects.install`
runs `systemctl enable --now studio-effects-loopback` on install and upgrade and
`disable --now` before removal, which also deletes the device. It never fails the
transaction: a container with no systemd prints the command instead. Only the
loopback is switched on; the daemon and the voice filter stay off until asked
for, because they hold the camera and the microphone. The daemon's error names
the command, since a hook that could not run leaves the reader with only that.
Omarchy's own relay, `Hardware ISP Camera`, is not an alternative input here: on
this machine it delivers no frames to anything.

Starting is not instant: systemd returns before the daemon has opened the
camera, so the widget re-reads the state until it agrees rather than concluding
from one silent reply that starting failed, and says "…" while it waits. A
button that looks inert gets pressed again.

**The preview must never open Studio Camera.** It is the obvious way to do it
and it breaks the video call. `v4l2loopback` permits ten openers, but the
second one's `REQBUFS` invalidates the first one's buffer pool: measured here, a
reader joining a device another reader was already streaming produced `Failed to
allocate a buffer` **in the one that was already working**. So the preview
cannot be a `QtMultimedia` `Camera` on the output device, however much shorter
that code would be. The daemon publishes a JPEG to `$XDG_RUNTIME_DIR`
instead, which contends with nothing.

**Preview pixels are physical pixels; panel dimensions are logical pixels.**
The original 320x180, quality-70 JPEG threw away detail before the widget could
show it. On this machine's 2x display it was then stretched over more than 500
physical pixels across: the 1080p camera was working, but the preview of it was
soft. Making a panel only a few centimetres wide does not justify a thumbnail
that undersamples its display.

The panel sends the size it draws the preview at, in physical pixels --
`preview on 760x428` for the 380-point panel on a 2x display -- and the daemon
encodes exactly enough to cover that box: one Lanczos reduction, at JPEG
quality 95 with the accurate integer DCT, drawn 1:1. The 1920-pixel preview
before it was right that a thumbnail must not undersample its display, but it
sent seven times the pixels the box can show and let the GPU reduce them with
mipmaps, which blend in a half-size level and are softer than the one Lanczos
pass. Mipmaps are now used only for a frame much bigger than the box.

The size is rounded up, never down, so a fractional scale gets the next whole
pixel and a 4:3 camera in the 16:9 box comes out taller than needed and is
cropped, not stretched. It is never bigger than the camera's frame. The size
rides on `on` rather than having a verb of its own: an older daemon reads the
first word, turns the preview on and ignores the rest, and a size it cannot
use is left off by the widget. Either way the daemon falls back to its 1920
ceiling -- too many pixels, never too few. The panel re-sends it when the box's
size or scale changes, and the daemon rebuilds its encoder.
`a_display_size_is_covered_without_upscaling` pins the arithmetic.
JPEG is still lossy: matching dimensions is not a pixel-identical copy.
`preview_preserves_fine_luma_detail` encodes and decodes a high-frequency luma
pattern at both 720p and 1080p and requires less than two levels of mean error;
a second pipeline test checks the real JPEG's dimensions, including 4:3,
smaller sources, and reducing a larger source to the 1920-pixel ceiling.

Requests for it follow the **daemon appearing**, not the panel opening. Sending
it once from `Panel.open()` is the obvious thing and it is wrong: the power
switch stops and restarts the daemon underneath a panel that stays open the
whole time, so `open()` never runs again and the new daemon is never asked. The
symptom is the honest one -- the panel reports that no preview is coming,
because none was requested -- which reads as the preview being broken rather
than as never having been asked for, and closing and reopening "fixes" it,
which points the investigation at the panel instead of the request.

It is written to a temporary name and `rename(2)`d into place: rename is atomic
within a filesystem, so a reader gets the previous whole frame or the next whole
frame, never half of one.
It is published only while a panel is open — the widget asks on open and again
on close — and the encoder is built on first use and dropped when nothing is
watching, taking the last frame with it, so a widget can never show a still of a
camera that is no longer running. A frame left behind by a daemon that was
killed rather than stopped is removed at the next start.

**Preview cadence follows the camera's frames, not a timer.** Every composited
frame is offered while the panel is open. The old 100 ms encoder throttle and
100 ms widget poll capped the preview at 10 fps even on a 30 fps camera. Both
are gone. The panel uses `FileView` with `preload: false` to watch the JPEG,
including creation and atomic replacement, without reading it a second time.
`Image` still decodes it asynchronously into the hidden half of the pair. If
another frame arrives during a decode, remember that a newer file is pending
and load it after the current decode completes; restarting each load can keep
a slow decoder from ever displaying anything. File notifications that land in
the same event-loop turn are coalesced with `Qt.callLater`.

This follows delivered frames even when low light slows the camera without
changing its advertised 30 fps caps. Do not replace it with a hardcoded 30 fps
timer: that still undersamples faster sources and re-decodes slower ones.

It must never wait for the encoder, either. `offer` hands the frame over and
returns; the encoder's own thread writes the JPEG the moment it is done, from
an appsink callback. It used to be collected by the next `offer` instead, which
held every finished JPEG for a whole camera frame -- 33 ms at 30 fps, 100 in
dim light -- and left the last frame of a camera that stopped unpublished. A
write that fails on that thread is reported by the next `offer`, since the
frame loop is where everything is reported. `appsrc` holds at most one queued
frame, drops the oldest queued frame on overflow, and never blocks the camera
loop. A slow encoder therefore loses preview frames instead of accumulating
latency and memory. The stuck-encoder deadline is two wall-clock seconds,
independent of FPS. `preview_offers_every_source_frame_without_timer_throttling`
checks fractional/24/60 fps caps and irregular input timestamps, and
`slow_preview_encoding_keeps_only_the_newest_queued_frame` holds a streaming
buffer while 127 newer frames arrive, then checks the bounded queue and newest
timestamp when the encoder resumes.

Waiting, which is what it did first, held the loop 1.1 ms at 720p and 2.8 ms at
1080p on every third frame the panel was open. This file once called that
"inside the noise", measured with the timing line -- which does not time the
preview at all. `cargo run --release --example preview_cost` times `offer`
itself. The low-resolution preview held about 0.2 ms and cost 1.2 ms of CPU per
encode, down from 2.7 at 1080p, because the frame is scaled before anything else
touches it and `jpegenc` takes NV12 as it is.

Measured for the 1280-pixel preview on 2026-10-06, this machine on AC with the `powersave` governor,
the example's synthetic frame, 60 offers at 10 fps, baseline x86-64 release
build. The extra quality costs CPU only while the panel is open, and the worker
still never holds the frame loop for the encode:

| source | old held median / worst | new held median / worst | old CPU / encode | new CPU / encode |
|---|---|---|---|---|
| 1280x720 | 0.17 / 0.26 ms | 0.82 / 1.02 ms | 1.00 ms | 12.33 ms |
| 1920x1080 | 0.16 / 0.23 ms | 0.44 / 0.86 ms | 1.17 ms | 11.50 ms |

At 10 fps the new encoder costs about 12% of one core on this synthetic frame.
This is not a measurement of the camera's image, Qt's decoder/rendering cost,
or battery power. Closing the panel still drops the encoder entirely.

For the 1920-pixel preview with the former 10 fps throttle, re-measured on
2026-10-07 with the same command,
AC and governor, the synthetic 720p source held the frame loop 0.42 ms median /
1.22 ms worst and cost 7.00 ms of CPU per encode; the native 1080p source held
it 1.52 / 1.93 ms and cost 20.33 ms of CPU per encode. That is about 20% of one
core at 10 fps for the synthetic full-HD preview, only while the panel is open.
These are separate runs rather than a controlled comparison: even the unchanged
720p path's timings moved with the machine's load and clock. They do not include
Qt's decoding and rendering, and are not a battery-power measurement.

After removing the throttle, `preview_cost` defaults to a 30 fps source and
accepts its FPS as an argument. On 2026-10-07, AC and the `powersave` governor,
the synthetic frame, release build, five warm-up frames and two seconds of
measured offers per size:

| command's FPS | source | held median / worst | CPU / offer | JPEGs published |
|---|---|---|---|---|
| 30 | 1280x720 | 0.38 / 0.90 ms | 6.17 ms | 60 / 60 |
| 30 | 1920x1080 | 0.93 / 1.74 ms | 15.33 ms | 60 / 60 |
| 60 | 1280x720 | 0.39 / 0.68 ms | 6.50 ms | 120 / 120 |
| 60 | 1920x1080 | 0.88 / 1.41 ms | 9.75 ms | 120 / 120 |

Reproduce with `cargo run --offline --release --example preview_cost -- 30`
and `-- 60` in `daemon/`. Published counts come from changes to the real JPEG's
mtime, not from counting calls to `offer`. CPU includes the worker; frame-loop
time does not wait for it. Different cadences change load and clocks, so the
per-offer costs are not a controlled comparison. These short runs exclude
Qt's decoding/rendering and do not measure battery power.

Encoding at the panel's size, measured on 2026-10-11 with
`cargo run --offline --release --example preview_cost -- 30 720x405`: AC and
`powersave`, the synthetic frame, release build. "Written" is the JPEG file's
mtime after the `offer` that handed over its frame; the HEAD row is the same
measurement run against the code before the change, in a scratch worktree:

| source -> encoded | frame loop held, median | CPU / offer | written after offer, median |
|---|---|---|---|
| 1920x1080 -> 1920x1080, before | 0.94 ms | 15.17 ms | 32.5 ms |
| 1920x1080 -> 1920x1080 | 0.02 ms | 13.50 ms | 12.8 ms |
| 1920x1080 -> 720x406 | 0.02 ms | **4.17 ms** | **3.7 ms** |
| 1280x720 -> 720x406 | 0.02 ms | 4.00 ms | 2.4 ms |

The CPU did not fall seven-fold with the pixels: Lanczos still reads the whole
1080p frame, and that is most of what is left. Moving the write off the frame
loop is why the held time is gone. Not measured: Qt's decode and upload, which
shrink with the pixels, the live camera, and battery.

Live verification on the configured USB camera, NPU matting, 1920x1080 with the
1920-pixel panel open: 180 processed source frames and 181 atomic JPEG publications
over 6.007 seconds, about 30 fps each (one frame of counting-boundary skew).
Source frames were counted from `--stats-every 1`; JPEGs from `IN_MOVED_TO` on
the runtime directory, without opening Studio Camera as a reader. The real
panel was opened and inspected. An offscreen Quickshell probe of its preview
item also decoded high-detail 1080p JPEG replacements at 24/30/60 fps and
recovered when the file was deleted and recreated. This verifies throughput,
not an end-to-end latency or battery-power figure.

**Voice focus is on the CPU on purpose, and that is the interesting part.** The
NPU thesis does not transfer to audio. Segmentation was worth moving because it
costs 12.4% of a core on the CPU and 1.6% on the NPU; RNNoise is an
85k-parameter GRU costing about 1%, so there is nothing to save and no power
story. Only a much heavier model -- DeepFilterNet, say -- would change that, and
it is not currently obtainable as ONNX. Do not put speech on the NPU here
without first measuring what it would actually buy.

It is also a separate unit and a separate process, and must stay that way. Voice
and camera are independent -- denoising a call with the camera off is normal --
and they fail independently, so a camera that will not start must not take the
microphone filter down with it. The widget therefore asks systemd about it
rather than the camera daemon, which knows nothing about audio.

The filter-chain runs as its own PipeWire instance rather than as a drop-in
under `~/.config/pipewire/pipewire.conf.d/`, because a drop-in is always loaded:
the filter would exist from login whether or not anyone wanted it. And
`capture.props` sets `node.passive = true`, so the microphone is only opened
when something records from Voice Focus -- otherwise leaving it on would hold
the mic, which is the audio version of leaving the camera light on.

**Voice Focus takes the default microphone, and must give it back.** Most
applications offer only "default", so a filter nobody can select is a filter
nobody uses. `voice-default claim` runs from `ExecStartPost` and `release` from
`ExecStopPost`, and the release half is the important one: the `voice_focus`
node exists only while the service does, so a default left pointing at it after
a stop points every one of those applications at a device that is gone.

The default is set **by node name**, through `pw-metadata`'s
`default.configured.audio.source`, not by the numeric id `wpctl set-default`
takes. Ids are handed out afresh whenever a node appears, so one saved at start
means nothing by the time it is read at stop.

Making it the default does **not** cause the filter to capture from itself,
despite appearances. That was seen once and chased for a long time; the cause
was several `pipewire -c` test instances running at once, each publishing its
own `voice_focus`, so one instance's capture linked to another's output. With a
single instance WirePlumber's `node.link-group` prevents the self-link, verified
by restarting the service with `voice_focus` already default and watching the
capture land on the hardware microphone. **Kill stray instances before
concluding anything about routing.**

**The filter's capture is pinned to the microphone it replaced, because
"default" stops meaning one once the filter is the default.** Left unpinned,
`capture.voice_focus` follows the default, which is now itself; WirePlumber
refuses that link and falls back to the highest-priority source left. With
Bluetooth earphones connected that is the headset's `bluez_input` loopback
(`priority.session` 2010 against the built-in microphone's 1648 on this
machine), and recording from it switches the headset out of A2DP into
hands-free. On an EDIFIER W820NB that switch failed ("Failure in Bluetooth
audio transport") and left the main PipeWire daemon idle in `ep_poll`,
answering no client, not even `pw-cli info 0`, until it was restarted. So
`claim` writes `target.object` for the capture node into the default metadata,
naming the previous default, *before* it moves the default; in the other order
the capture is relinked to the headset the moment the default changes.
Verified with the earphones connected: capture linked to the built-in
microphone, a recording from `voice_focus` came back as two 48 kHz channels,
and the headset stayed on `a2dp-sink`. Someone who had chosen the headset's
microphone as their default gets it pinned, which is what they asked for.

Every PipeWire call in `voice-default` runs under `timeout`. When PipeWire
froze, `release` hung in `pw-metadata` until systemd killed it 90 s later. The
unit ended `failed` and the saved default was left naming `voice_focus`, a
node that no longer existed, for every later login.

`release` asks whether the filter still holds the default by reading
`default.configured.audio.source`, not `default.audio.source`. It runs from
`ExecStopPost`, after the filter has exited, and by then WirePlumber has
already moved the effective default to another microphone -- so a check on the
effective one always concluded someone else had taken it, and never gave the
default back. Running `release` by hand with the filter still up passes either
way, which is how this hid; test it through `systemctl --user stop`.

**Measuring audio here is harder than it looks, and three separate mistakes
each read as "silence".** Record with `timeout -s INT`, not plain `timeout`:
SIGTERM leaves `pw-record` a file with no data chunk, which reads as silence
rather than as a broken file. Target nodes by **name**, never by the id from
`wpctl status`: ids are reassigned constantly and a stale one records from
whatever now holds it. And never test a denoiser with a sine wave -- RNNoise is
built to remove exactly that, so a pure tone proves nothing either way. Use a
broadband, amplitude-modulated signal, and always record the raw microphone in
the *same run* to prove the sound reached it at all.

**Ports existing does not mean the graph runs.** A filter-chain publishes its
ports from the config before the graph is verified, so `pw-link` showed
`voice_focus:capture_FL` and `capture_FR` for a graph that was refusing to start
and producing pure silence. Checking the port list looked like verification and
was not. Read the log: `pipewire -c <conf>` with `log.level = 2` says exactly
what is wrong, and a working graph reports no error at all.

**Ask the plugin for stereo; do not widen a mono graph afterwards.** RNNoise
ships `noise_suppressor_mono` and `noise_suppressor_stereo`, and the mono one is
the obvious choice for a microphone -- but a mono source is monitored through
one speaker only, and every way of widening it afterwards fails. Measured
against a tone the microphone heard at 10%:

| graph | result |
|---|---|
| mono plugin, one output | passes audio, ch1 exactly 0.000% |
| mono plugin, output named twice | refused: "already used as output 0, use copy" |
| mono plugin + `copy` node, two outputs | silence |
| mono plugin, stereo `playback.props` | silence |
| **stereo plugin** | **two ports in and out, audio on both channels** |

So the config uses `noise_suppressor_stereo` and lets the graph work out its own
ports. Do not set `audio.channels` or `audio.position` on `capture.props` to
help: that made the capture node adopt the microphone array's four channels
instead of negotiating the two the plugin wants.

**Framing is a problem about holding still, not about tracking.** Finding the
subject is free -- the mask is already a per-pixel map of them, so `subject_box`
is a scan of 65k values and no second inference. A face detector would cost
another model and could disagree with the one doing the compositing, which shows
as the frame drifting away from the cut-out.

Everything in `framing.rs` exists to keep the crop still: a dead zone the subject
may drift inside before anything moves, heavy easing once it does, a zoom cap
because the crop is scaled back up and past a point the picture is visibly soft,
and a hold when the subject is lost rather than a snap to the full frame. A frame
that follows every twitch is worse than one that never moves -- the viewer sees
the room sliding behind a subject who appears pinned, and reads it as a broken
camera. The tests are written against that, not against tracking accuracy.

How far it crops is the one thing people reach for, because it depends entirely
on how far away they sit -- so the limit is live-adjustable and shown as a slider
while framing is on, not fixed at startup. It defaults to 2x rather than
something tighter for the same reason: someone well back from the camera needs
the room, and a cap that never binds for a close subject is invisible to them.

**Capture can be larger than output, and the composite still runs at output
size.** Framing crops and scales back up, so cropping from a frame the same size
as the output always costs sharpness. Capturing 1920x1080 for a 1280x720 output
gives the crop real pixels: zooming to 150% is then a straight 1:1 read.

The order this demands is resample **first**, composite after. Blurring at the
capture size and scaling down afterwards would run the expensive stages on the
bigger frame for nothing -- 26.21 ms against 12.26 for the same output. The
resample costs about 1 ms (1.1 on a P-core, 1.7 on an E-core, 1080p to 720p),
and only when it is actually doing something: an uncropped frame at matching
sizes takes a row copy rather than a bilinear identity. A USB camera adds its
own share on the capture thread, since the bigger picture has to be decoded:
5.2 ms of MJPEG at 1080p against 3.5 at 720p.

The consequence is that the mask must be read over the crop rather than the
whole frame, which is what `MaskUpscaler::aim` is for. Get that wrong and the
cut-out drifts away from the person.

The crop runs **last** in the sense that matters -- segmentation still sees the
whole captured frame, so both always see
the whole frame. A subject who walks outside the crop still has to be findable,
or the camera could never follow them back.

**Run the daemon the way the unit runs it, not the way you would type it.** A
`bool` field in clap is a bare flag, and a unit has no way to omit an argument,
so `--framing=${FRAMING}` met `--framing` and the service exited
2/INVALIDARGUMENT in a restart loop. Every manual test passed, because every
manual test typed `--framing` by hand. Switches therefore take a value
(`on`/`off`/empty) and need `action = clap::ArgAction::Set` -- a `value_parser`
alone does not stop clap inferring a flag, and that failure is at runtime in the
service rather than at compile time. `test/unit-args-test.sh` runs the daemon
with the unit's own ExecStart so this cannot come back.

**Adding a setting means four places, and the parser is the one that gets
forgotten.** A new knob needs: the daemon's `Settings` and its socket command,
the `json()` reply, one of the widget's row lists, and **`parseStatus`**.
Skipping the last one is silent: the panel renders a row, the daemon accepts
changes, and the value sits at its minimum while the daemon plainly uses
something else. It showed up as Smoothness reading 1 against a daemon reporting
2. A test now walks `PARAMS` against a parsed reply so that fails instead.

`panelRows` walks three lists, not one, and which you want is decided by how the
row is operated rather than by what it holds: `PARAMS` is stepped with the arrow
keys, `TOGGLES` is flipped with enter, `CHOICES` is one of a set the daemon
supplies. A choice is five places, not four, because the daemon reports both the
current value and the list of them -- `supportedParams` wants both before it
will show the row, which is what makes a machine with one model installed get no
Model row instead of a row that cycles back to itself.

**The panel draws one list of rows in three places, and the cursor still walks
it as one list.** `panelRows` is unchanged: the effects are drawn as a row of
buttons, toggles and choices as a grouped list, params as sliders, each keeping
its index into `rows`, and the drawing order is the list's order. So up and down
must count the row of effects as one stop (`nextStop`) -- walking it a button at
a time down a column reads as the cursor going sideways -- and left and right on
it move along it (`effectNeighbour`) without choosing; enter chooses, as
everywhere. A dragged slider snaps through `snapParam` to the values the arrow
keys step through, so a setting set by mouse can be stepped back to exactly.

The preview's rounded corners are the panel's own color painted over them, not
a `MultiEffect` mask. A layer re-renders the frame through an offscreen texture,
and the preview's whole point is 1:1 physical pixels (see "Preview pixels are
physical pixels"). On a see-through popup theme the paint would show, so there
the corners stay square. Every radius follows `Style.cornerRadius`: a theme with
square corners gets square cards and square buttons.

**One glyph, and state lives in the tooltip.** The bar icon started as a camera
and stopped being honest once the same widget also switched a microphone
filter -- half of what it controls is not a camera. It is sparkles now, which
say "effects" without claiming a device.

The glyph deliberately does not change with state. The bar already dims an
inactive widget and accents an active one, so a second encoding in the glyph is
a third source of truth that will eventually disagree with the other two. What
the glyph can no longer say, the tooltip does, and it has to name both halves:
with one icon, someone whose camera is off and whose microphone filter is on has
no other way to tell why the widget looks active.

**The widget owns no settings, and that is the point.** The daemon holds the
effect and the blur radius and answers every command with its whole state, so
there is one copy of the truth and the widget only ever shows it.
`manifest.json`'s `barWidget.schema` is empty for that reason -- it once
declared `effect` and `blurStrength`, written before the daemon existed, and
keeping them would have given the widget a second opinion that goes stale the
moment the CLI, a keybinding or another monitor changes anything. The usual rule
about mirroring a setting in three places does not apply to state that belongs
to something else.

**The camera switch stops the process, so live settings have to be written
down.** Turning the camera off is not a pause: it stops the daemon, and every
setting the panel changed lived only in that process. Coming back from the
config file meant the switch quietly undid the last several things the user had
done. `state.rs` saves the panel-changeable settings to
`~/.local/state/studio-effects/settings.json` on every change and applies them
over the config at startup.

On change, not on exit -- systemd stops the daemon with a signal, and anything
written only on the way out is the thing that never runs. Written to a temporary
name and renamed, so a daemon killed mid-write leaves the previous choices
rather than half of the new ones. And a remembered `replace` is refused when no
image is configured, exactly as the socket refuses it: restoring a state the
socket would not have allowed is how the camera comes back showing nothing.

Only what the panel can change is saved. Resolution, model and camera stay with
the config, because remembering those would make editing that file look broken.

**Settings change over a socket, never by restarting.** Restarting the service
to change an effect drops the camera for a second, which on a live call is a
black frame everyone sees. `control.rs` listens on a unix socket in
`$XDG_RUNTIME_DIR` and the frame loop reads the settings once per frame -- once,
because a frame that blurred with one radius and blended with another would
tear.

The client is a separate short-lived binary rather than a library, because the
bar widget runs inside the `omarchy-shell` process and spawning a command whose
stdout is one line of JSON is the shape Omarchy plugins already use. Every reply
carries the full state, so a caller never has to ask twice, and a refusal is
both an `"error"` field and a non-zero exit -- a widget that only checked the
exit status and one that only parsed the JSON would each otherwise miss it.

Two failure modes are handled explicitly and both are worth keeping: a socket
left by a killed daemon is removed, but only after trying to connect to it,
because that is the only way to tell a stale file from a daemon already running.
And a daemon that cannot get its socket still runs -- it is a working camera
that merely cannot be reconfigured, which is not worth dying over.

**A USB camera has exactly one consumer, and the service is usually it.** Once
`studio-effects.service` is running it holds `/dev/video0`, so any manual
`studio-effects-daemon` run against the same camera produces no frames at all.
It does not error -- `v4l2src` simply never delivers a buffer, so the daemon
prints its two startup lines and then sits there looking like it hung, or like
whatever you just changed broke the pipeline. `systemctl --user stop
studio-effects` before testing by hand. This costs at least one debugging
session per person who forgets, so it is worth suspecting early: startup lines
present, no timing lines, no error.

**Ask the camera what it can do, and hold the source to one mode ahead of
decodebin.** `decodebin` accepts anything, so `v4l2src` behind it never learns
what is wanted downstream and opens the camera's largest mode. The 720p default
spent its life decoding 1080p MJPEG and scaling it down: 6.35 ms of CPU a frame,
where asking for 720p costs 3.52. Nothing showed it, because the decode runs on
GStreamer's capture thread and the timing line times only the frame loop -- a
third of the daemon's CPU, and in no number in this file.

Asking for a size and a rate the camera may not have is the other half of that
mistake, and it is why nothing here is a fixed default. `camera.rs` reads the
camera's modes -- `v4l2src` taken to READY, which starts nothing and leaves the
recording light off, then its caps queried -- and `pick` chooses under a ceiling:
the biggest size that fits under `WIDTH` x `HEIGHT`, the highest rate at or
under `FPS`, raw over MJPEG at a tie. `FPS` is a ceiling and not a demand: this
camera has no 60 and a hard 60 fails to negotiate, so a 60 that meant "exactly"
would refuse to open on most machines. A size the camera lacks is held to what it has -- 4K asks get 1080p,
1024x576 gets 960x540 -- and never scaled up to, and a 4:3 camera stays 4:3
rather than being stretched.

**What zero means depends on where the model runs.** `WIDTH`, `HEIGHT` and `FPS`
default to 0, and `camera::ceiling` turns that into 1920x1080 at up to 30 where
the model is on an NPU or GPU and 1280x720 at up to 30 on the CPU alone. The
defaults must not be tuned for the best machine: on the CPU, 1080p is 2.25 times
the pixels to decode, blur and blend, and the CPU thread picker above assumes a
30 fps frame.

The ceiling was 60 on an NPU, and the default model cannot hold it there.
Matting waits 13-16 ms for the NPU, nearly all of a 16.7 ms frame. Fed a 60 fps
stream in the camera-free harness, it ran at 108% of the budget and published
54 fps unevenly -- frames dropped by the appsink, not a steady rate -- at 74% of
a core against 39% at 30; segmentation held 60. No camera on this machine has a
60 fps mode, which is how it went unseen. `FPS=60` is still there for anyone
whose camera and model can take it. A 2017 i5 on battery held 30 fps at 720p with the frame loop half
idle -- 17 ms of 33 -- which is the point to aim for. The segmenter is built
before the camera is probed for exactly this reason. Anything set in the config
wins, and the daemon says when it has applied the CPU ceiling.

**The camera is asked to keep its frame rate, and that is not a CPU problem.**
Webcams commonly stretch their exposure in dim light and silently drop to 8-10
fps (`exposure_dynamic_framerate`, on by default). It looked like the daemon
being slow -- the output was 8.0 fps at 46% of a core -- and turning the control
off gave 30.8 fps; the same camera with it left on gave 14.9 fps on this machine in
the same room. So the daemon sets it off through `v4l2src`'s own `extra-controls`,
which a camera without the control skips silently (checked: exit 0, nothing
printed), so it is offered to every source. Two things follow. It is **not
restored**: the setting lasts until the camera is replugged, so it outlives the
daemon, and `HOLD_FRAMERATE=off` is the way to leave the camera alone. And it
trades a slideshow for a darker, noisier picture, which is the better way round
for a call and the worse one for a photograph. It takes a value (`on`/`off`) like
`--framing`, because a unit cannot omit an argument.

When testing it, set the control to a known value first and say what you found it
as. A check that starts from the value it is trying to produce proves nothing, and
"restoring" a camera to what you assumed it was is how it ends up changed.

A mode slower than 15 fps loses to a usable smaller one, because cameras offer
uncompressed 1080p at 3-5 fps beside their real modes and the size alone must
not win. Only the last resort is slow.

Two things in the caps bit and are worth knowing. GStreamer folds sizes that
share a width and a rate into a **list**, `height=(int){ 480, 360 }`, so a
parser that reads only single numbers silently loses the 4:3 mode -- the first
version did, and a request for 640x480 quietly got 848x480. And a raw mode is
listed twice, once as `DMA_DRM` for GPU-memory pipelines, which is left out.

The daemon says what it got, once, on the first frame --
`camera delivers image/jpeg 1920x1080 at 30/1 fps` -- and that line is the one to
read before believing a capture setting did what it says. Measured over counted
frames, with a capture-only run subtracted:

```bash
time gst-launch-1.0 -q v4l2src device=/dev/video0 num-buffers=90 \
  ! decodebin ! videoconvert ! videoscale \
  ! video/x-raw,format=NV12,width=1280,height=720,framerate=30/1 ! fakesink sync=false
# and again with the preference ahead of decodebin:
#   v4l2src ... ! 'image/jpeg,width=1280,height=720,framerate=30/1;image/jpeg;video/x-raw' ! decodebin ...
```

Hardware MJPEG decode is not the next step. Through VA-API, via ffmpeg because
GStreamer's `va` plugin is a separate package, it cost more than twice the CPU
of `jpegdec`: downloading the decoded surface to system memory dominates.
Re-measured with `gst-plugin-va` installed (`jpegparse ! vajpegdec ! vapostproc`
to NV12) in the camera-free harness: decode alone fell from 10.3 to 6.6 ms of
CPU a frame, but the whole daemon cost more, 13.9-14.2 ms against 12.9-13.3,
with every frame-loop stage slower -- copying the frame once first did not
change that. `tools/cycles.py` reported it as 43% fewer cycles, all of the
saving being work moved into the kernel driver, which it does not count.

**Backgrounds are a folder, read on every command, decoded off the frame
loop.** Every JPG and PNG in `BACKGROUND_DIR` (default
`~/.config/studio-effects/backgrounds`) is a choice, named for its file, with
`BACKGROUND` offered first. Three things are not the obvious way round:

- **The folder is re-scanned per socket command, not watched.** A readdir of a
  few dozen files costs microseconds, and it means an image dropped in is there
  the next time the panel opens with nothing running in between. A choice whose
  file has gone falls to the first image left.
- **A switch decodes on its own thread**, and the old image stays on screen
  until the new one is ready. A 4K photograph decodes slowly enough to drop
  frames, and a switch made mid-call must not. One that will not decode puts
  the setting back to the image on screen, and the decode is bounded and
  watches the bus: a file that is not an image is an error that ends no
  stream, and an unbounded pull waited for it forever.
- **Names are file names, so they have spaces, commas and quotes.** The
  `backdrop` command takes the rest of the line, not the next word; the saved
  settings read it with an escape-aware string reader rather than the scalar
  `field`; and the decoder gets its path as a property, never spliced into the
  pipeline text, where a quote was syntax. Names the line protocol cannot carry
  -- a control character, a space at either end -- are not offered.

Only JPG and PNG, because their decoders are in -good, which the package
depends on. WebP and HEIC need -bad.

**The model's output is a probability, not an alpha.** Using it directly is what
made a waving hand look transparent: the camera motion-blurs it, the model is
honestly unsure, and 0.5 composites the hand half-way into its own blurred copy.
A viewer does not read that as uncertainty. `mask.rs` steepens the curve with a
smoothstep so confident pixels go solid, and keeps a narrow soft band at the
silhouette because that band is what makes hair look like hair -- a hard
threshold fixes the ghosting and produces a cut-out instead.

Temporal smoothing is deliberately mild. It steadies edges while someone sits
still, but it is a lag: turned up, it smears the silhouette behind anyone who
moves, which is a worse version of the problem it was added to fix.

**Loading v4l2loopback leaves a device behind, and it is not ours to leave.**
`modprobe v4l2loopback` with no arguments creates one device of its own, "Dummy
video device (0x0000)", and the unit then added Studio Camera beside it. On a
machine where nothing else configures the module -- a second laptop, on a fresh
install, was where it showed -- every application listed a useless second camera
between the real one and ours. It does not show on the machine this was written
on, because Omarchy's camera setup loads the same module first with options of
its own, which is also why it went unseen.

The obvious fix, `devices=0`, is wrong, and the reason is the whole design of
`studio-effects-loopback-prepare`. Both units load one module and whichever goes
first decides its options; a `devices=0` that won the race on a machine with
Omarchy's MIPI camera would leave the built-in camera with no device at all. So
the helper changes nothing about how the module loads. It acts only when it is
the one that loaded it, removes only the one device the module makes by default,
and only if nothing has it open; a vendor camera, Studio Camera and anything open
are never touched. An existing install has the module loaded already, so the
package's upgrade hook runs `--remove-stray` as well. `test/loopback-prepare-test.sh`
holds each of those to a made-up /sys, since the cases that matter are the ones
where deleting a device would be wrong.

**The first run: the widget asks, a terminal does.** The intended flow is
`omarchy plugin add`, then the panel offers Use prebuilt or Build from source. The
installer will not: it clones files and runs nothing, so a fresh plugin has no
daemon behind it. And the widget must not: it is unsandboxed code inside the
shell, and building a package and answering a `sudo` prompt are not things to do
from a process nobody is watching. So it opens `packaging/setup.sh` in a terminal
window -- Omarchy's floating one, the default terminal as the fallback -- and
polls for `/usr/bin/studio-effects-daemon` until it appears. Rule 3 below is
about what the widget does, and it still holds: the terminal is the person's,
and the password prompt is answered in it.

"Not installed" is its own state and not a flavour of "not running", because the
fix is different -- install one, not start one -- and because the camera and voice
rows would only fail there, as "systemd refused", which sends anyone looking in
the wrong place. Only a definite exit 1 from `test -x` counts. A check that could
not run says nothing, and answering it with "not installed" would offer to
reinstall something that is there.

The release branch is independent of the checkout: it downloads the published
package in a temporary directory, checks a SHA-256 pinned in the script, and
only then runs `sudo pacman -U`. The URL, filename, checksum, and OpenVINO
version constraint must move together on a new release. A different installed
OpenVINO or architecture refuses that branch and directs the person to the
source choice; it never downgrades libraries or silently starts building.
Downloads and sudo work remain in the visible terminal. The widget makes one
bounded, unauthenticated request for public release metadata when first-run
setup opens, and refreshes it every five minutes while that panel is open.
Drafts, missing package assets, and failed checks never enable the prebuilt
row. Keyboard navigation skips it, and both panel activation and the host
installer guard it. This metadata check is the only network exception below.

Three things about the source-build branch are not the obvious way round, and each was a
mistake waiting to be made:

- **It builds in a clone under `~/.cache`, never in the plugin's folder.**
  makepkg leaves `src` and `pkg` symlinks beside the PKGBUILD, and Omarchy's
  validator refuses a plugin folder containing a symlink -- so a build in place
  would leave the plugin unable to be validated or updated. (It shows on a
  development checkout that has been built in: `omarchy plugin validate .`
  fails on `packaging/src`. Validate a clean copy.)
- **It builds from a checkout of its own.** The PKGBUILD reads `git archive HEAD`
  of the directory above it, so a copy of the files, or a folder inside somebody's
  dotfiles repository, would build nothing or the wrong project. The script
  refuses both, with the reason. It is also why the plugin must be added with
  `omarchy plugin add` and not copied in with `git archive | tar`, which is fine
  for the QML and useless for this.
- **The path reaches the shell as an argument and is quoted twice.** Omarchy's
  launcher joins its arguments into one string that a shell parses, so a path with
  a space or a `$(...)` in it would run as something else. `%q` quotes it first;
  `test/model-test.js` holds the launch script to that, and it was checked
  against a path made of metacharacters.

There is no handle on the terminal window, so the widget cannot tell "still
working" from "closed early". The panel says which it knows -- that setup was
asked for -- and lets it be asked again.

**Devices are found by card label, never by number.** A loopback takes whatever
number is free when it is created, and that changes: the same machine with the
same setup gave /dev/video51 one boot and /dev/video10 the next. The unit does
not request a number, `device.rs` resolves the label, and Omarchy's own camera
relay does the same thing for the same reason. Anything that hardcodes
/dev/videoN works until the next reboot.

**The daemon owns the loopback, the widget owns nothing.** All state lives in
the daemon; the widget reads and commands it over IPC. A bar surface exists per
monitor, so anything the widget owned is state two monitors could disagree about.

**`bar` is a facade, not the Bar.** What gets injected is a `PluginBarApi`
(`shell/Ui/PluginBarApi.qml`): presentation state mirrored as plain properties,
operations delegated through scoped callbacks. First-party panels get the real
`Bar.qml` and can write its properties; a plugin cannot. Anything shared and
mutable is exposed there **readonly** with a `setX()` beside it —
`centerHoverRevealSuppressed` / `setCenterHoverRevealSuppressed()` is the one
this plugin touches. Assigning to a readonly QML property throws a `TypeError`
rather than failing quietly, and the throw takes out the rest of the calling
function, so **call the setter and feature-test it with `typeof … ===
"function"`**, never `"name" in bar` — the `in` check passes on a readonly
property and tells you nothing.

**Closing may not depend on anything.** `close()` hides first and does the rest
after. The panel is a full-screen layer-shell surface holding keyboard focus:
anything that throws ahead of `controller.hide()` strands the user behind a
surface that eats every key and click, including the escape and the
outside-click that would have dismissed it, and the bar reads as frozen.
Omarchy 4.0.3 turned `centerHoverRevealSuppressed` readonly and did exactly
that. Order the function so the release is unconditional.

**A dropped frame beats a late frame.** This is a live camera. If segmentation
or compositing overruns, ship the previous mask rather than delaying the frame —
a stale edge for one frame is invisible, a stutter is not.

## Dev workflow

```bash
# Use /usr/bin/python3 explicitly: a version manager (mise) shims a python3
# on PATH that has no openvino, and the import error looks like a missing package.
/usr/bin/python3 tools/convert.py   # ONNX → static FP16 IR in models/
/usr/bin/python3 tools/bench.py     # per-device latency, re-run after model changes
/usr/bin/python3 tools/load.py      # per-device CPU cost at a real 30 fps cadence
taskset -c 4-7 /usr/bin/python3 tools/cycles.py 20 now -- daemon/target/release/studio-effects-daemon ...

cd daemon && cargo test             # reference tests for the hot loops and the mask
cargo run --release --example preview_cost   # the preview's cost, which the timing line cannot see
cargo run --release --example devices        # every model on every device; add `-- frame.nv12 1280x720` for a real scene
cargo build --release --example frame_cost && taskset -c 2 target/release/examples/frame_cost 1920x1080 1280x720 108 3
bash test/unit-args-test.sh         # the systemd unit's arguments, against the real daemon

# After an OpenVINO update the daemon dies in the loader (exit 127, "cannot open
# libopenvino_c.so.<version with the dots removed>"). Cargo will NOT fix it on
# its own: no source changed, so it reuses the linked binary and prints
# `Finished` over a broken one. Force the relink, and check what you got.
touch daemon/src/main.rs && cargo build --release --manifest-path daemon/Cargo.toml
ldd daemon/target/release/studio-effects-daemon | grep openvino_c

omarchy plugin validate .           # manifest + entry points
bash test/model-test.sh             # Model.js under plain node, no compositor
bash test/setup-test.sh             # the setup script: dry run, and the layouts it refuses
bash test/loopback-prepare-test.sh  # the loopback helper, against a made-up /sys
bash test/voice-check.sh            # does Voice Focus pass your voice? (talk into it)

# Reinstall AND restart, in that order. Reinstalling alone leaves the running
# shell on the cached Model.js, which fails as a widget that does nothing rather
# than as an error -- see below.
git archive HEAD | tar -x -C ~/.config/omarchy/plugins/shilai_li.studio-effects
omarchy-restart-shell
QT_FORCE_STDERR_LOGGING=1 /usr/lib/qt6/bin/qmllint -I /usr/share/omarchy/shell BarWidget.qml
```

Saving under `~/.config/omarchy/plugins/` hot-reloads QML, so the edit loop is
save then open the panel. **Two things do not hot-reload.** An already-bound
`IpcHandler` target belongs to the first handler bound to it for the life of the
shell process, so adding a method and reinstalling leaves
`omarchy-shell <id> <newMethod>` answering `Function not found` while everything
else works; `Model.js`'s imported copy is cached the same way. Both need
`omarchy-restart-shell`. The panel changing while the IPC does not is exactly
what makes this hard to spot -- it reads as the widget failing to do the thing,
not as a stale handler.

This has now cost time twice, and the second time from the other direction: a
plugin reinstalled while the shell was already running kept the old `Model.js`,
so the widget never sent a command that had just been added to it. Nothing
logged, nothing looked broken, and the panel rendered perfectly -- it simply did
not do the new thing. **Compare the shell's start time against the plugin
directory's mtime before believing anything else**:

```bash
ps -o lstart= -p $(pgrep -x quickshell | head -1)
date -r ~/.config/omarchy/plugins/shilai_li.studio-effects/Model.js
```

If the files are newer than the shell, that is the bug, whatever the symptom
looks like.

Reading qmllint output: `qs.Commons` and `qs.Ui` cannot resolve outside
Quickshell, so every file emits a cascade of `[import]`, `[unqualified]`,
`[unresolved-type]` and friends. That is noise; the shipped built-ins emit the
same. Compare *categories* against `omarchy-recent-paths`, not counts -- a
category ours emits that theirs does not is the one worth chasing.

Model provenance: MediaPipe Selfie Segmentation, taken as the ONNX export from
`onnx-community/mediapipe_selfie_segmentation` on Hugging Face. **Not** the
upstream `.tflite` — it carries a MediaPipe custom op
(`Convolution2DTransposeBias`) that OpenVINO's tflite frontend has no translator
for, so `read_model` fails on it outright. The `.tflite` is kept out of the repo
for that reason; don't re-add it as "the original".

## Rules for agents

1. Read the real file before writing. Recent Paths answers most "how does a bar
   widget…" questions; `/usr/share/omarchy/shell/README.md` answers the rest.
2. Measure before optimising, and put the number in this file. Every performance
   claim here is reproducible with a command in the repo.
3. The plugin half runs unsandboxed inside the shell. No network except the
   read-only public release availability check described above, no `sudo`, and
   nothing written outside `~/.local/state/omarchy/studio-effects/`. The one
   thing it may start is a terminal window running `packaging/setup.sh`, on a
   person's say-so, because a terminal is theirs to watch and answer a password
   in -- the widget itself still builds nothing and runs no `sudo`.
4. Keep settings mirrored: `manifest.json`'s `barWidget.schema`, the daemon's
   config, and whatever clamps them.
5. Never enable effects on a camera the user did not point the daemon at, and
   never leave the loopback holding a frame after the daemon exits — a frozen
   last frame on a live call is worse than no device.
6. Before declaring the widget done: `omarchy plugin validate` clean, qmllint
   *categories* matching `omarchy-recent-paths` (not counts — the shipped
   built-ins emit the same noise outside Quickshell), `bash test/model-test.sh`
   green, and the panel actually opened and looked at. All four have caught
   something the others did not.
7. Palette colours are `Commons.Color.<token>`, never a bare `Color.<token>`.
   Qt 6.12 ships its own `Color` type, so the bare name resolves to that and
   reads come back `undefined` with no load-time error. Pair `import qs.Commons`
   with `import qs.Commons as Commons`, as `docs/omarchy-shell.md` ("Theme
   tokens") requires. `Style` and `Util` stay on the unqualified import.
