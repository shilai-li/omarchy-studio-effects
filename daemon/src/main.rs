//! studio-effects-daemon -- read a camera, blur the background, publish the
//! result as a second camera.
//!
//! See AGENTS.md for the measurements the design follows. The short version:
//! inference is cheap on the NPU and colour conversion is not, so the frame
//! never leaves NV12 and only the small grid the model needs is ever converted.


use anyhow::{Context, Result};
use std::sync::{Arc, Mutex};
use studio_effects_daemon::control::{self, Effect, Fixed, Settings};
use studio_effects_daemon::{background, camera, device, fill, framing, mask, nv12, preview, segmenter, state};
use clap::Parser;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(about = "NPU-accelerated camera background effects", version)]
struct Args {
    /// Camera to read: `auto` (pick the first real camera), a /dev/video path,
    /// or a card label to look up.
    #[arg(short, long, default_value = "auto")]
    input: String,

    /// v4l2loopback to publish to: a /dev/video path, or a card label to look
    /// up. Omitted, frames are processed and dropped -- which is how the
    /// pipeline gets measured without a loopback.
    #[arg(short, long)]
    output: Option<String>,

    /// List every v4l2 device with its card label, then exit.
    #[arg(long)]
    list_devices: bool,

    /// Size of the picture published, in pixels. Zero asks the camera: the
    /// biggest mode it has up to 1920x1080, which is what most cameras top out
    /// at and more than any call transmits. A size the camera does not have is
    /// held to the nearest one it does, never scaled up to.
    #[arg(long, default_value_t = 0)]
    width: u32,

    #[arg(long, default_value_t = 0)]
    height: u32,

    /// The most frames a second to ask for. A ceiling, not a demand: the camera
    /// runs at the fastest rate it offers at or under this, so a ceiling of 60
    /// gives 60 on a camera that has it and 30 on one that does not, where
    /// insisting on 60 would refuse to open the second.
    ///
    /// Zero, the default, is 30 on every machine: see camera::ceiling for why
    /// not 60 where there is an NPU. Set it to 60 to ask a camera that has it.
    #[arg(long, default_value_t = 0)]
    fps: u32,

    /// Ask the camera to keep its frame rate: on or off.
    ///
    /// Many webcams stretch their exposure in dim light and silently drop to
    /// 8-10 fps, which reaches a call as a slideshow whatever the software does.
    /// Holding the rate trades that for a darker, noisier picture. The setting
    /// lasts until the camera is replugged, so it outlives the daemon, and a
    /// camera without the control ignores it. Takes a value for the same reason
    /// `--framing` does: a unit cannot omit an argument.
    #[arg(long, default_value = "on", value_parser = parse_switch,
          action = clap::ArgAction::Set)]
    hold_framerate: bool,

    /// Capture from the camera at this size and publish at --width/--height.
    ///
    /// Only useful with framing. The crop is taken from the captured frame and
    /// scaled to the output, so capturing larger gives the crop real pixels to
    /// use: from 1920x1080 down to a 1280x720 output, zooming to 150% costs no
    /// sharpness at all, where capturing at the output size has to upscale.
    ///
    /// Zero follows --width/--height, which is what you want without framing --
    /// capturing larger then costs a rescale of every frame for nothing.
    #[arg(long, default_value_t = 0)]
    capture_width: u32,

    #[arg(long, default_value_t = 0)]
    capture_height: u32,

    /// Force a device instead of taking the best available (NPU, GPU, CPU).
    #[arg(long, value_parser = parse_device)]
    device: Option<String>,

    /// What to do with the background.
    #[arg(long, value_enum, default_value_t = Effect::Blur)]
    effect: Effect,

    /// Image to stand behind you when --effect replace. Offered first, beside
    /// whatever is in --background-dir.
    #[arg(long)]
    background: Option<String>,

    /// A folder of JPG and PNG images to choose between in the panel. Empty
    /// means ~/.config/studio-effects/backgrounds; the unit passes it either way.
    #[arg(long)]
    background_dir: Option<String>,

    /// Background blur radius in pixels, at the frame's own scale.
    #[arg(long, default_value_t = 20)]
    blur: usize,

    /// Repeats of the box blur, 1 to 3. One is cheapest and can look boxy
    /// against a hard edge; two is close enough to a Gaussian for a background.
    #[arg(long, default_value_t = 1)]
    passes: usize,

    /// Darken the background, 0 to 100. Makes the subject stand out without
    /// touching them.
    #[arg(long, default_value_t = 0)]
    dim: u32,

    /// Drain colour from the background, 0 to 100.
    #[arg(long, default_value_t = 0)]
    desat: u32,

    /// Track the subject and keep them centred: on or off.
    ///
    /// Takes a value rather than being a bare flag, because the systemd unit
    /// has no way to omit an argument and must pass `--framing=${FRAMING}`
    /// whatever the setting is. An empty value counts as off, for the same
    /// reason `--background` does.
    ///
    /// `action = Set` is required: clap infers a flag for any `bool` field and
    /// a `value_parser` alone does not change that, so without it the argument
    /// still refuses to take a value -- and the failure is at runtime, in the
    /// service, not at compile time.
    #[arg(long, default_value = "off", value_parser = parse_switch,
          action = clap::ArgAction::Set)]
    framing: bool,

    /// Furthest the framing may crop in, as a percentage: 200 is 2x. The crop
    /// is scaled back to the output size, so past this the picture goes soft --
    /// but someone sitting far from the camera needs the room, which is why the
    /// default is not tighter.
    #[arg(long, default_value_t = 200)]
    framing_zoom: u32,

    /// How far the subject may drift before the camera moves at all, as a
    /// fraction of the crop. Zero makes the frame chase every twitch.
    #[arg(long, default_value_t = 0.06)]
    framing_dead_zone: f32,

    /// How much of the current crop to keep each frame, 0 to 0.99. Higher is
    /// slower and steadier.
    #[arg(long, default_value_t = 0.92)]
    framing_smoothing: f32,

    /// How hard to push the model's probabilities toward solid foreground or
    /// solid background. 1 uses them as-is, which is what made moving limbs
    /// look transparent.
    #[arg(long, default_value_t = 3.0)]
    mask_gain: f32,

    /// Weight kept from the previous frame's mask, 0 to 0.95. Steadies edges
    /// while you hold still; too much smears the silhouette when you move.
    /// Applies to `segmentation` only: `matting` gets smoothing that adapts to
    /// motion instead, which a single weight cannot express.
    #[arg(long, default_value_t = 0.5)]
    mask_smoothing: f32,

    /// Which model to segment with: `segmentation`, `matting`, `ppmatting`, or
    /// a path.
    ///
    /// segmentation  MediaPipe selfie segmentation. 0.8 ms, a hard-edged mask.
    /// matting       RobustVideoMatting at 640x352. A true alpha matte with
    ///               recurrent state, so edges hold still between frames.
    /// ppmatting     PP-MattingV2 at 512x512. Sharp single-frame portrait
    ///               matte (NPU/CPU).
    #[arg(long, default_value = "matting")]
    model: String,

    #[arg(long, default_value = "/tmp/studio-effects-cache")]
    cache: String,

    /// Print a timing line every N frames. 0 turns timing off, which is what a
    /// service wants -- otherwise it writes a line a second to the journal
    /// forever.
    #[arg(long, default_value_t = 60)]
    stats_every: u64,

    /// Write one processed frame here as a PNG, then exit. The only way to see
    /// what the composite actually looks like without a loopback device.
    #[arg(long)]
    snapshot: Option<String>,
}

/// Accepts the words a config file and a socket command already use, so the
/// same setting is not spelled three different ways depending on where it is
/// written.
/// A bare name means one of the models we ship; anything with a separator is a
/// path. Installed models win over the checkout's, so a running service is not
/// quietly using whatever happens to be in a working tree.
fn resolve_model(name: &str) -> String {
    if name.contains('/') || name.ends_with(".xml") {
        return name.to_string();
    }
    for dir in ["/usr/share/studio-effects/models", "models"] {
        let candidate = format!("{dir}/{name}.xml");
        if std::path::Path::new(&candidate).exists() {
            return candidate;
        }
    }
    format!("models/{name}.xml")
}

/// Every model that could be loaded, by bare name, nearest first.
///
/// Discovered rather than listed, so installing a third model makes it appear
/// in the panel without the widget or the daemon knowing its name.
fn installed_models() -> Vec<String> {
    // The first directory holding any model wins outright, rather than the two
    // being merged. resolve_model already prefers an installed model over a
    // checkout's, and a union would additionally offer whatever a working tree
    // happens to contain -- half-converted files, or the same model under both
    // its upstream name and ours.
    for dir in ["/usr/share/studio-effects/models", "models"] {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<String> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "xml"))
            .filter_map(|p| p.file_stem()?.to_str().map(str::to_string))
            .collect();
        if !found.is_empty() {
            found.sort();
            return found;
        }
    }
    Vec::new()
}

fn parse_switch(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        // Empty is off: the unit passes the argument unconditionally, so an
        // unset environment variable arrives as an empty string.
        "off" | "false" | "no" | "0" | "" => Ok(false),
        other => Err(format!("expected on or off, got {other:?}")),
    }
}

fn parse_device(s: &str) -> Result<String, String> {
    match s.to_ascii_uppercase().as_str() {
        d @ ("NPU" | "GPU" | "CPU") => Ok(d.to_string()),
        other => Err(format!("unknown device {other}, expected NPU, GPU or CPU")),
    }
}

/// Everything sized by the model's mask: the upscaler that stretches it to
/// `width`, the filter that conditions it, and the buffer it is copied into.
///
/// A recurrent model gets motion-adaptive smoothing rather than the plain blend:
/// the plain one trailed four or five stepped copies of a waving hand's edge
/// behind it, and none at all left a still edge shimmering. See
/// `MaskFilter::motion_adaptive`.
fn mask_stage(seg: &segmenter::Segmenter, width: usize, args: &Args) -> (nv12::MaskUpscaler, mask::MaskFilter, Vec<f32>) {
    let filter = if seg.recurrent {
        mask::MaskFilter::motion_adaptive(args.mask_gain, 0.95, 0.7, seg.size.len())
    } else {
        mask::MaskFilter::new(args.mask_gain, args.mask_smoothing, seg.size.len())
    };
    (nv12::MaskUpscaler::new(width, seg.size), filter, vec![0.0f32; seg.size.len()])
}

/// Per-stage timing, because a frame budget is the only thing that matters here.
struct Timings {
    frames: u64,
    prep: f64,
    infer: f64,
    blur: f64,
    blend: f64,
    frame: f64,
    /// When this window of frames began, and the process's CPU time then.
    since: Instant,
    cpu_since: Option<f64>,
}

impl Timings {
    fn new() -> Self {
        Self {
            frames: 0,
            prep: 0.0,
            infer: 0.0,
            blur: 0.0,
            blend: 0.0,
            frame: 0.0,
            since: Instant::now(),
            cpu_since: process_cpu_seconds(),
        }
    }

    /// The stages, then what the stages cannot show: the frame rate the camera
    /// is really delivering, and the CPU the whole process spent per frame.
    ///
    /// The stages are the frame loop alone, and they were once all anyone
    /// read. The camera's MJPEG was being decoded on GStreamer's capture thread
    /// at twice the size anyone asked for, a third or more of the daemon's
    /// CPU, in no stage; and in dim light the camera drops to 8-10 fps, which
    /// turns every "per second" figure worked out from 30 into fiction.
    fn report(&mut self, device: &str, budget_ms: f64) {
        let n = self.frames as f64;
        let total = self.prep + self.infer + self.blur + self.blend + self.frame;
        let wall = self.since.elapsed().as_secs_f64();
        let whole = match (process_cpu_seconds(), self.cpu_since) {
            (Some(now), Some(then)) => format!(
                ", {:.2} ms of CPU a frame over every thread, {:.1}% of a core",
                1e3 * (now - then) / n,
                100.0 * (now - then) / wall
            ),
            _ => String::new(),
        };
        println!(
            "{device:>3}  {:5.2} ms/frame  (prep {:4.2}  infer {:4.2}  blur {:4.2}  blend {:4.2}  frame {:4.2})  \
             {:5.1}% of a {budget_ms:.1} ms budget  --  {:.1} fps{whole}",
            total / n,
            self.prep / n,
            self.infer / n,
            self.blur / n,
            self.blend / n,
            self.frame / n,
            100.0 * (total / n) / budget_ms,
            n / wall,
        );
        *self = Self::new();
    }
}

/// CPU time this whole process has used, every thread included, in seconds.
///
/// `CLOCK_PROCESS_CPUTIME_ID` rather than /proc/self/stat: /proc counts in
/// 10 ms ticks, which over a ten-frame window rounds the per-frame figure to
/// whole milliseconds. This clock is exact to the nanosecond.
fn process_cpu_seconds() -> Option<f64> {
    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, tp: *mut Timespec) -> i32;
    }
    const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
    let mut t = Timespec { sec: 0, nsec: 0 };
    // SAFETY: clock_gettime writes one timespec through a pointer to a live one.
    let ok = unsafe { clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &mut t) } == 0;
    ok.then(|| t.sec as f64 + t.nsec as f64 * 1e-9)
}

/// Encode one NV12 buffer to a PNG through a throwaway pipeline.
fn write_png(buffer: &gst::Buffer, info: &gst_video::VideoInfo, path: &str) -> Result<()> {
    let desc = format!("appsrc name=src ! videoconvert ! pngenc ! filesink location={path}");
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("snapshot pipeline was not a pipeline"))?;
    let src = pipeline
        .by_name("src")
        .context("no appsrc")?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow::anyhow!("src was not an appsrc"))?;
    src.set_caps(Some(&info.to_caps()?));

    pipeline.set_state(gst::State::Playing)?;
    src.push_buffer(buffer.copy())
        .map_err(|e| anyhow::anyhow!("pushing the snapshot frame: {e:?}"))?;
    src.end_of_stream()
        .map_err(|e| anyhow::anyhow!("ending the snapshot stream: {e:?}"))?;

    // Wait for the encoder to actually finish writing before returning.
    if let Some(bus) = pipeline.bus() {
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(5)) {
            match msg.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => anyhow::bail!("snapshot failed: {}", e.error()),
                _ => {}
            }
        }
    }
    pipeline.set_state(gst::State::Null)?;
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();

    if args.list_devices {
        for (dev, label) in device::list()? {
            println!("{dev:<16} {label:?}");
        }
        return Ok(());
    }

    gst::init().context("initialising GStreamer")?;

    // Resolve output first so `auto` input selection never picks the loopback
    // this daemon publishes to (which can land on /dev/video0 when it starts
    // before USB cameras probe).
    let output = args
        .output
        .as_deref()
        .map(|spec| {
            device::resolve(spec).with_context(|| {
                // The one device this daemon cannot make for itself, and the
                // first thing a fresh install trips over.
                if spec == "Studio Camera" {
                    "Studio Camera is created by the loopback service, which needs root: \
                     sudo systemctl enable --now studio-effects-loopback"
                } else {
                    "resolving the output device"
                }
            })
        })
        .transpose()?;

    let input = if args.input.is_empty() || args.input.eq_ignore_ascii_case("auto") {
        device::pick_default(output.as_deref())?
    } else {
        device::resolve(&args.input)?
    };
    if output.as_deref() == Some(input.as_str()) {
        anyhow::bail!(
            "input and output both resolved to {input} ({:?}); set INPUT to a camera card label \
             or \"auto\" in ~/.config/studio-effects.conf (run --list-devices to see cameras)",
            args.output.as_deref().unwrap_or(&input)
        );
    }

    let models = installed_models();
    // A path names one file and loads exactly that. Reducing it to its bare
    // name, which this once did, looked the name up among the installed models
    // first -- so `--model ~/checkout/models/matting.xml` quietly ran the
    // installed matting.xml, an older and smaller one, and every comparison
    // made against the checkout's measured the installed model twice.
    let explicit = args.model.contains('/') || args.model.ends_with(".xml");
    let mut loaded = if explicit {
        args.model.clone()
    } else {
        args.model.trim_end_matches(".xml").to_string()
    };
    let mut seg = segmenter::Segmenter::new(&resolve_model(&loaded), &args.cache, args.device.as_deref())?;
    println!("segmenting on {} with the {} model", seg.describe(), seg.model);

    // What the camera can do decides what is asked of it. A size and a rate
    // from the config are a ceiling to pick under, and zero means "whatever it
    // has, up to 1080p". Both settings used to be taken as facts about a camera
    // nobody had asked, so one without 1080p was stretched to it and one
    // without 60 fps would not open.
    let modes = camera::probe(&input).unwrap_or_else(|e| {
        eprintln!("could not ask {input} what it can do ({e:#}); assuming 1280x720 at 30 fps");
        Vec::new()
    });
    // What is affordable depends on where the model runs, so the defaults do
    // too: see camera::ceiling. Anything the config sets wins over them.
    let on_cpu = seg.device == "CPU";
    let (auto_w, auto_h, auto_fps) = camera::ceiling(on_cpu);
    let max_fps = if args.fps == 0 { auto_fps } else { args.fps };
    let auto = args.width == 0 || args.height == 0;
    if on_cpu && (auto || args.fps == 0) {
        println!(
            "running on the CPU alone: asking the camera for at most {}x{} at {} fps unless the \
             config says otherwise (WIDTH, HEIGHT, FPS)",
            if auto { auto_w } else { args.width },
            if auto { auto_h } else { args.height },
            max_fps
        );
    }
    let (want_w, want_h) = if auto { (auto_w, auto_h) } else { (args.width, args.height) };
    let out_mode = camera::pick(&modes, want_w, want_h, max_fps);

    // Capture bigger than the output only when asked to, for framing's sake.
    let capture_asked = args.capture_width != 0 && args.capture_height != 0;
    let cap_mode = if capture_asked {
        camera::pick(&modes, args.capture_width, args.capture_height, max_fps)
    } else {
        out_mode
    };

    // No modes at all -- a device that would not say -- keeps the old way of
    // asking: the config's size, or 1280x720, held to 30 fps.
    let fallback = camera::Mode {
        media: camera::Media::Jpeg,
        width: if auto { 1280 } else { args.width },
        height: if auto { 720 } else { args.height },
        rate: (max_fps.min(30) as i32, 1),
    };
    let cap = cap_mode.unwrap_or(fallback);
    let (cap_w, cap_h) = (cap.width, cap.height);
    let fps = cap.rate;

    // The output is what was asked for, or the camera's own size when nothing
    // was -- and never bigger than what is captured, since a picture scaled up
    // from a smaller camera is no better than the camera's own and costs more
    // to blur.
    let (mut out_w, mut out_h) = match (auto, out_mode) {
        (true, Some(m)) => (m.width, m.height),
        (true, None) => (fallback.width, fallback.height),
        (false, _) => (args.width, args.height),
    };
    if out_w > cap_w || out_h > cap_h {
        println!("the camera has no {out_w}x{out_h}; publishing {cap_w}x{cap_h}");
        (out_w, out_h) = (cap_w, cap_h);
    }
    // NV12's chroma is half the size in both directions.
    (out_w, out_h) = (out_w & !1, out_h & !1);
    let fps_text = format!("{}/{}", fps.0, fps.1);

    // The source is held to the mode picked, ahead of decodebin. decodebin
    // accepts anything, so without this v4l2src never learns what is wanted
    // downstream and opens the camera's largest mode: the 720p default was
    // decoding 1080p MJPEG and scaling it down on every frame, 6.35 ms of CPU
    // where asking for 720p costs 3.52 -- on the capture thread, where the
    // timing line never sees it. Then anything, so a device that reported
    // nothing usable still opens and videoscale makes up the difference.
    let wanted = if cap_mode.is_some() {
        cap.caps()
    } else {
        format!(
            "video/x-raw,width={cap_w},height={cap_h},framerate={fps_text};\
             image/jpeg,width={cap_w},height={cap_h},framerate={fps_text};image/jpeg;video/x-raw"
        )
    };
    // Quoted because the value holds commas; a source without the control skips
    // it without a word, so it is safe to offer to every camera.
    let hold = if args.hold_framerate {
        format!(" extra-controls=\"{}\"", camera::HOLD_FRAMERATE)
    } else {
        String::new()
    };
    let src = format!(
        "v4l2src name=camera device={input}{hold} ! {wanted} ! decodebin ! videoconvert ! videoscale \
         ! video/x-raw,format=NV12,width={cap_w},height={cap_h},framerate={fps_text} \
         ! appsink name=sink max-buffers=2 drop=true sync=false",
    );
    let pipeline = gst::parse::launch(&src)
        .context("building the capture pipeline")?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("capture pipeline was not a pipeline"))?;
    let sink = pipeline
        .by_name("sink")
        .context("no appsink")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow::anyhow!("sink was not an appsink"))?;

    // The output half is optional so the pipeline can be measured on a machine
    // with no spare loopback device -- creating one needs root.
    //
    // Output caps are set from the first camera frame's VideoInfo (carrying its
    // colorimetry and chroma-site) rather than fixed in the launch string.
    // Leaving colorimetry unspecified at 1080p makes GStreamer infer BT.709 on
    // appsrc while v4l2sink fixates to BT.601 (2:4:7:1), which disables
    // passthrough on videoconvert and burns ~30% of a core running a full-frame
    // BT.709->BT.601 matrix conversion over pixels that were already BT.601.
    let out = output
        .as_ref()
        .map(|dev| -> Result<(gst::Pipeline, gst_app::AppSrc)> {
            let desc = format!(
                "appsrc name=src is-live=true format=time \
                 ! videoconvert ! video/x-raw,format=YUY2 ! v4l2sink device={dev} sync=false",
            );
            let p = gst::parse::launch(&desc)
                .context("building the output pipeline")?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow::anyhow!("output pipeline was not a pipeline"))?;
            let s = p
                .by_name("src")
                .context("no appsrc")?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow::anyhow!("src was not an appsrc"))?;
            p.set_state(gst::State::Playing)?;
            Ok((p, s))
        })
        .transpose()?;

    pipeline.set_state(gst::State::Playing)?;
    println!(
        "reading {} at {}x{}{}",
        input,
        out_w,
        out_h,
        match &output {
            Some(d) => format!(", writing {d}"),
            None => ", discarding output (pass --output to publish)".into(),
        }
    );

    // Give the camera's auto-exposure a moment before snapshotting, or the
    // frame is a dark one that says nothing about mask quality.
    let snapshot_at = 30;

    // `w`/`h` are the output, which is what everything downstream of the
    // resample works in. The capture size is only the segmentation's and the
    // crop's business.
    let (w, h) = (out_w as usize, out_h as usize);
    let (cw, ch) = (cap_w as usize, cap_h as usize);
    let scaling = (cw, ch) != (w, h);
    if scaling {
        println!("capturing {cap_w}x{cap_h}, publishing {out_w}x{out_h}");
    }

    // The published frame, built fresh each time rather than copied from the
    // input: the input is the capture size and this is the output size.
    // Rebuilt with the input's colorimetry once the first frame arrives so
    // videoconvert on the output pipeline stays in passthrough.
    let mut out_info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, out_w, out_h)
        .fps(gst::Fraction::new(fps.0, fps.1))
        .build()?;
    let out_y_stride = out_info.stride()[0] as usize;
    let out_uv_stride = out_info.stride()[1] as usize;

    // Recycle output NV12 buffers instead of allocating and freeing ~3 MB via
    // malloc/mmap on every frame.
    let out_pool = gst::BufferPool::new();
    {
        let mut cfg = out_pool.config();
        cfg.set_params(Some(&out_info.to_caps()?), out_info.size() as u32, 2, 0);
        out_pool.set_config(cfg)?;
        out_pool.set_active(true)?;
    }

    // The sharp frame at output size: the capture, cropped and scaled. The
    // composite needs it alongside the blurred copy, so it cannot be built in
    // place.
    let mut sharp_y = vec![0u8; out_y_stride * h];
    let mut sharp_uv = vec![0u8; out_uv_stride * h.div_ceil(2)];
    let mut blur = nv12::Blur::new(w, h);
    let mut fill = fill::Fill::new();
    let (mut upscaler, mut mask_filter, mut mask) = mask_stage(&seg, w, &args);

    // Empty counts as unset: the systemd unit passes --background and
    // --background-dir unconditionally, because it has no way to omit one.
    let background_file = args.background.as_deref().filter(|p| !p.is_empty()).map(PathBuf::from);
    let background_dir = args
        .background_dir
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(background::default_dir);
    if let Some(file) = background_file.as_ref().filter(|f| !f.is_file()) {
        eprintln!("the configured background {} is not there", file.display());
    }
    let backdrops = background::scan(background_file.as_deref(), Some(&background_dir));
    if backdrops.is_empty() && args.effect == Effect::Replace {
        anyhow::bail!(
            "--effect replace needs an image: --background <image>, or some in {}",
            background_dir.display()
        );
    }

    let mut initial = Settings {
        effect: args.effect,
        blur: args.blur,
        passes: args.passes.clamp(1, 3),
        dim: args.dim.min(100),
        desat: args.desat.min(100),
        framing: args.framing,
        zoom: args.framing_zoom.clamp(100, 300),
        resume: if args.effect == Effect::None {
            Effect::Blur
        } else {
            args.effect
        },
        has_background: false,
        backdrop: String::new(),
        backdrops: Vec::new(),
        preview: false,
        preview_size: None,
        model: loaded.clone(),
    };

    // What the panel last set wins over what the config starts with. Turning
    // the camera off stops this process, so without this every live change is
    // undone by the switch that is meant only to pause the camera.
    initial.refresh_backdrops(backdrops);
    state::restore(&mut initial);
    initial.refresh_backdrops(initial.backdrops.clone());

    // The chosen background is decoded before the first frame, as the single
    // configured one always was, so starting on `replace` shows it at once.
    // Later switches decode off the frame loop. One that will not decode is
    // said and skipped: a bad file in a folder is not worth the camera.
    let mut backdrop: Option<background::Background> = None;
    let mut backdrop_from: Option<PathBuf> = None;
    let mut loading: Option<background::Loading> = None;
    let mut failed: Option<PathBuf> = None;
    if let Some(path) = initial.backdrop_path() {
        match background::Loading::start(path.clone(), out_w, out_h).wait(Duration::from_secs(30)) {
            Ok(bg) => {
                backdrop = Some(bg);
                backdrop_from = Some(path);
            }
            Err(e) => {
                eprintln!("cannot use the background {}: {e:#}", path.display());
                failed = Some(path);
            }
        }
    }

    // A remembered model that is no longer installed -- uninstalled, renamed,
    // or saved on another machine -- falls back to what the config asked for
    // rather than failing to start. A path asked for explicitly wins over
    // anything remembered: it is a deliberate choice of one file.
    if explicit || !models.iter().any(|m| *m == initial.model) {
        initial.model = loaded.clone();
    }
    if initial.model != loaded {
        match segmenter::Segmenter::new(&resolve_model(&initial.model), &args.cache, args.device.as_deref()) {
            Ok(other) => {
                println!("restoring the {} model chosen last time", initial.model);
                seg = other;
                loaded = initial.model.clone();
                // The restored model may see a different grid, so everything
                // sized by the mask must be rebuilt to match it.
                (upscaler, mask_filter, mask) = mask_stage(&seg, w, &args);
            }
            Err(e) => {
                eprintln!("cannot load the remembered {} model: {e:#}", initial.model);
                initial.model = loaded.clone();
            }
        }
    }
    let settings = Arc::new(Mutex::new(initial));

    match control::serve(
        Arc::clone(&settings),
        Fixed {
            device: seg.device.clone(),
            models: models.clone(),
            input: input.clone(),
            output: output.clone().unwrap_or_else(|| "(none)".into()),
            width: out_w,
            height: out_h,
            preview_path: preview::Preview::path_for_runtime()
                .to_string_lossy()
                .into_owned(),
            background_file: background_file.clone(),
            background_dir: Some(background_dir.clone()),
        },
    ) {
        Ok(path) => println!("control socket at {}", path.display()),
        // A daemon that cannot be controlled is still a daemon that works, so
        // this is worth saying and not worth dying over.
        Err(e) => eprintln!("no control socket: {e:#}"),
    }
    let mut timings = Timings::new();
    let mut frame_no = 0u32;
    let mut preview: Option<preview::Preview> = None;

    let mut framer = framing::Framing::new(
        cap_w,
        cap_h,
        args.framing_zoom as f32 / 100.0,
        args.framing_dead_zone,
        args.framing_smoothing,
    );
    let mut resampler = nv12::Resampler::new(w);
    let mut resampler_uv = nv12::Resampler::new(w / 2);
    let mut aimed: Option<framing::Rect> = None;

    // A frame left by a daemon that was killed rather than shut down is a
    // picture of somebody's camera sitting in the runtime directory. Drop
    // cleans it up on an orderly exit; this covers the rest.
    let _ = std::fs::remove_file(preview::Preview::path_for_runtime());

    let camera = pipeline.by_name("camera");
    let mut announced = false;
    let mut cached_in_caps: Option<gst::Caps> = None;
    let mut cached_in_info: Option<gst_video::VideoInfo> = None;

    loop {
        let sample = match sink.pull_sample() {
            Ok(s) => s,
            // End of stream is the source finishing on purpose; anything else
            // is the camera going away under us. They have to be told apart:
            // exiting cleanly on a glitch looks like a successful shutdown, so
            // Restart=on-failure leaves the service down and the user's camera
            // silently stops working until they notice.
            Err(_) if sink.is_eos() => break,
            Err(e) => anyhow::bail!("the camera stopped delivering frames: {e}"),
        };

        // Said once, on the first frame, because what the camera agreed to is
        // the one fact no setting shows. The 720p default spent its whole life
        // decoding 1080p, and this line would have said so.
        if !announced {
            announced = true;
            let caps = camera.as_ref().and_then(|c| c.static_pad("src")).and_then(|p| p.current_caps());
            if let Some(s) = caps.as_ref().and_then(|c| c.structure(0)) {
                let rate = s.get::<gst::Fraction>("framerate").ok();
                println!(
                    "camera delivers {} {}x{} at {} fps",
                    s.name(),
                    s.get::<i32>("width").unwrap_or(0),
                    s.get::<i32>("height").unwrap_or(0),
                    rate.map_or("?".into(), |r| format!("{}/{}", r.numer(), r.denom())),
                );
            }
        }
        let sample_caps = sample.caps().context("sample had no caps")?;
        if cached_in_caps.as_deref() != Some(sample_caps) {
            let parsed = gst_video::VideoInfo::from_caps(sample_caps)?;
            out_info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, out_w, out_h)
                .fps(gst::Fraction::new(fps.0, fps.1))
                .colorimetry(&parsed.colorimetry())
                .chroma_site(parsed.chroma_site())
                .build()?;
            if let Some((_, src)) = &out {
                src.set_caps(Some(&out_info.to_caps()?));
            }
            cached_in_caps = Some(sample_caps.to_owned());
            cached_in_info = Some(parsed);
        }
        let info = cached_in_info.as_ref().expect("set above");
        let src_buf = sample.buffer().context("sample had no buffer")?;

        // Strides live on the VideoInfo, not the frame: v4l2 pads rows, so a
        // plane is never simply width bytes wide.
        let y_stride = info.stride()[0] as usize;
        let uv_stride = info.stride()[1] as usize;

        let in_frame = gst_video::VideoFrameRef::from_buffer_ref_readable(src_buf, &info)?;
        let y_in = in_frame.plane_data(0)?;
        let uv_in = in_frame.plane_data(1)?;

        // Read once per frame: the socket thread may change these at any point,
        // and a frame that blurred with one radius and blended with another
        // would tear.
        let (effect, blur_radius, passes, dim, desat, want_framing, zoom, want_preview, preview_size, wanted_model, wanted_backdrop) = {
            let s = settings.lock().expect("settings mutex poisoned");
            (s.effect, s.blur, s.passes, s.dim, s.desat, s.framing, s.zoom, s.preview, s.preview_size, s.model.clone(), s.backdrop_path())
        };

        // A background switch is decoded on a thread of its own and swapped in
        // when ready; until then the old one stays up. A file that will not
        // decode puts the setting back to the one on screen, and is not tried
        // again until something else has been chosen.
        if let Some(result) = loading.as_ref().and_then(|job| job.poll()) {
            let job = loading.take().expect("polled a job that is there");
            match result {
                Ok(bg) => {
                    backdrop = Some(bg);
                    backdrop_from = Some(job.path);
                }
                Err(e) => {
                    eprintln!("cannot use the background {}: {e:#}", job.path.display());
                    let mut s = settings.lock().expect("settings mutex poisoned");
                    let shown = s.backdrops.iter().find(|c| Some(&c.path) == backdrop_from.as_ref()).map(|c| c.name.clone());
                    if let Some(name) = shown {
                        s.backdrop = name;
                    }
                    failed = Some(job.path);
                }
            }
        }
        if failed.is_some() && failed != wanted_backdrop {
            failed = None;
        }
        if let Some(want) = wanted_backdrop {
            let on_screen = backdrop_from.as_ref() == Some(&want);
            let underway = loading.as_ref().is_some_and(|job| job.path == want);
            if !on_screen && !underway && failed.as_ref() != Some(&want) {
                loading = Some(background::Loading::start(want, out_w, out_h));
            }
        }

        // Swapping the model costs one frame: the compile is cached, so it is
        // milliseconds, and a recurrent model starts from zeroed state as it
        // would on any other first frame. Done here rather than on the socket
        // thread because the segmenter belongs to this loop and nothing else
        // may touch it mid-inference.
        //
        // It must also happen before the frame is written, not after. Writing
        // first put the camera into the outgoing segmenter and then inferred on
        // the incoming one, whose input tensor no one had written: `Tensor::new`
        // hands back uninitialised memory, so the swap frame segmented whatever
        // the allocator was holding. With `matting` that frame is not merely
        // wrong, it is permanent -- the garbage becomes the recurrent state and
        // is fed back for the life of the daemon, so switching models appeared
        // to do nothing until the camera was turned off and on again.
        if wanted_model != loaded {
            match segmenter::Segmenter::new(&resolve_model(&wanted_model), &args.cache, args.device.as_deref()) {
                Ok(other) => {
                    println!("switched to the {} model on {}", other.model, other.describe());
                    seg = other;
                    loaded = wanted_model;
                    // The new model may see a different grid, so everything
                    // sized by the mask is rebuilt and the upscaler re-aimed.
                    (upscaler, mask_filter, mask) = mask_stage(&seg, w, &args);
                    aimed = None;
                }
                Err(e) => {
                    // Keep the working model and put the setting back, so the
                    // panel shows what is running rather than what was asked
                    // for and refused.
                    eprintln!("cannot load the {wanted_model} model: {e:#}");
                    settings.lock().expect("settings mutex poisoned").model = loaded.clone();
                }
            }
        }

        let t = Instant::now();
        let net = seg.size;
        nv12::write_model_input(y_in, uv_in, cw, ch, y_stride, uv_stride, net, seg.input_buffer()?);
        timings.prep += t.elapsed().as_secs_f64() * 1e3;

        let t = Instant::now();
        seg.infer_into(&mut mask)?;
        timings.infer += t.elapsed().as_secs_f64() * 1e3;
        mask_filter.apply(&mut mask);

        // Which part of the captured frame the output shows. The whole of it
        // unless framing has cropped in.
        let t = Instant::now();
        let crop = if want_framing {
            framer.set_max_zoom(zoom as f32 / 100.0);
            framer.update(&mask, net)
        } else {
            None
        }
        .unwrap_or(framing::Rect { x: 0.0, y: 0.0, w: cw as f32, h: ch as f32 });

        // Crop and scale into the sharp output-sized frame. Done before the
        // composite, not after: blurring at the capture size would throw away
        // the whole point of capturing larger, since the expensive stages would
        // run on the bigger frame and then be scaled down.
        if aimed != Some(crop) {
            resampler.aim(crop.x, crop.w, cw);
            resampler_uv.aim(crop.x / 2.0, crop.w / 2.0, cw / 2);
            upscaler.aim(
                crop.x * (net.w - 1) as f32 / cw as f32,
                crop.w * (net.w - 1) as f32 / cw as f32,
                crop.y * (net.h - 1) as f32 / ch as f32,
                crop.h * (net.h - 1) as f32 / ch as f32,
            );
            aimed = Some(crop);
        }
        // Nothing to scale and nothing cropped away: the camera's own planes
        // are the sharp frame, read where they are. Resampling a frame onto
        // itself is three milliseconds of bilinear arithmetic for an
        // identity, and copying it into a buffer of its own was two full-frame
        // copies a frame for the blur and the blend to read back -- and most
        // frames are this case, framing off and capture the same size as
        // output.
        let untouched = !scaling
            && crop.x == 0.0
            && crop.y == 0.0
            && crop.w == cw as f32
            && crop.h == ch as f32;
        let (fg_y, fg_uv, fg_y_stride, fg_uv_stride): (&[u8], &[u8], usize, usize) = if untouched {
            (y_in, uv_in, y_stride, uv_stride)
        } else {
            resampler.luma(y_in, &mut sharp_y, y_stride, out_y_stride, h, crop.y, crop.h, ch);
            resampler_uv.chroma(
                uv_in, &mut sharp_uv, uv_stride, out_uv_stride, h / 2,
                crop.y / 2.0, crop.h / 2.0, ch / 2,
            );
            (&sharp_y, &sharp_uv, out_y_stride, out_uv_stride)
        };
        timings.frame += t.elapsed().as_secs_f64() * 1e3;

        let mut dst = out_pool
            .acquire_buffer(None)
            .map_err(|e| anyhow::anyhow!("acquiring output buffer: {e:?}"))?;
        {
            let dst_ref = dst.get_mut().expect("a freshly made buffer is writable");
            let mut out_frame = gst_video::VideoFrameRef::from_buffer_ref_writable(dst_ref, &out_info)?;
            let [y_out, uv_out, _, _] = out_frame.planes_data_mut();

            // The background is drawn into the output first and the subject
            // painted back over it afterwards, so neither the blur nor the
            // image has to know anything about the mask. The blur reads the
            // sharp frame itself and an image covers every pixel, so only an
            // output that is the sharp frame -- no effect, or an image that
            // is not decoded yet -- starts as a copy of it.
            if effect == Effect::None || (effect == Effect::Replace && backdrop.is_none()) {
                for row in 0..h {
                    y_out[row * out_y_stride..][..w].copy_from_slice(&fg_y[row * fg_y_stride..][..w]);
                }
                for row in 0..h / 2 {
                    uv_out[row * out_uv_stride..][..w].copy_from_slice(&fg_uv[row * fg_uv_stride..][..w]);
                }
            }

            // Prepared once for the fill ahead of the blur and the blend after it.
            let t = Instant::now();
            if effect != Effect::None {
                upscaler.prepare(&mask);
            }
            timings.blend += t.elapsed().as_secs_f64() * 1e3;

            let t = Instant::now();
            match effect {
                Effect::Replace => {
                    if let Some(bg) = &backdrop {
                        bg.paint(y_out, uv_out, w, h, out_y_stride, out_uv_stride);
                    }
                }
                Effect::Blur => {
                    // Repeated box blur converges on a Gaussian. Two passes is
                    // the point where the boxiness stops being visible against
                    // a hard edge, which is why it is the default. At half or
                    // quarter size when the radius allows -- see nv12::Blur.
                    // The background only: blurring the subject along with it
                    // smears them into it as a glow -- see fill.rs.
                    blur.apply_filled_from((fg_y, fg_uv, fg_y_stride, fg_uv_stride), y_out, uv_out, w, h,
                                           out_y_stride, out_uv_stride, blur_radius, passes, &mut fill,
                                           &upscaler);
                }
                Effect::None => {}
            }

            // On the background only, and before the blend, so the subject is
            // never dimmed or drained along with what is behind them.
            if effect != Effect::None {
                nv12::tint(y_out, uv_out, w, h, out_y_stride, out_uv_stride, dim, desat);
            }
            timings.blur += t.elapsed().as_secs_f64() * 1e3;

            let t = Instant::now();
            if effect != Effect::None {
                nv12::blend_luma(fg_y, fg_y_stride, y_out, &upscaler, w, h, out_y_stride);
                nv12::blend_chroma(fg_uv, fg_uv_stride, uv_out, &upscaler, w / 2, h / 2, out_uv_stride);
            }
            timings.blend += t.elapsed().as_secs_f64() * 1e3;
        }

        drop(in_frame);

        // Built on first use and dropped when nothing is watching, so a daemon
        // nobody has a panel open on runs no encoder at all -- and the stale
        // last frame is removed with it, rather than left for a widget to show
        // as if the camera were still on.
        if want_preview {
            // Rebuilt when the widget's size changes -- another monitor, another
            // scale -- because the encoded size is fixed in the pipeline's caps.
            if preview.as_ref().is_some_and(|p| p.target() != preview_size) {
                preview = None;
            }
            if preview.is_none() {
                match preview::Preview::new(out_h as i32, out_w as i32, preview_size) {
                    Ok(p) => {
                        let (pw, ph) = p.size();
                        println!("preview encoding at {pw}x{ph}");
                        preview = Some(p);
                    }
                    Err(e) => eprintln!("preview unavailable: {e:#}"),
                }
            }
            if let Some(p) = &mut preview {
                // A failed preview is a stale picture in a widget. That is not
                // a reason to drop somebody's video call, so it is reported
                // once and the frame loop carries on.
                if let Err(e) = p.offer(&dst, &out_info) {
                    eprintln!("preview frame dropped: {e:#}");
                }
            }
        } else if preview.is_some() {
            preview = None;
        }

        if let Some(path) = &args.snapshot {
            frame_no += 1;
            if frame_no >= snapshot_at {
                write_png(&dst, &out_info, path)?;
                println!("wrote {path}");
                break;
            }
        }

        if let Some((_, src)) = &out {
            src.push_buffer(dst).ok();
        }

        timings.frames += 1;
        if args.stats_every > 0 && timings.frames >= args.stats_every {
            timings.report(&seg.device, 1e3 * f64::from(fps.1) / f64::from(fps.0.max(1)));
        }

    }

    pipeline.set_state(gst::State::Null)?;
    if let Some((p, _)) = &out {
        p.set_state(gst::State::Null)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole-process figure rests on this parse, and it exists for work on
    /// other threads -- the capture thread is not the frame loop. So the work
    /// here is done on a thread of its own while this one only waits.
    #[test]
    fn process_cpu_counts_other_threads() {
        let before = process_cpu_seconds().expect("/proc/self/stat is readable");
        std::thread::spawn(move || {
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while process_cpu_seconds().unwrap_or(before) - before < 0.1 && Instant::now() < deadline {
                std::hint::black_box((0..10_000u64).sum::<u64>());
            }
        })
        .join()
        .unwrap();
        let spent = process_cpu_seconds().unwrap() - before;
        assert!(spent >= 0.1, "only {spent:.3} s counted");
    }
}
