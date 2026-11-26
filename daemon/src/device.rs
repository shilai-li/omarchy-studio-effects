//! Finding a v4l2 device by what it is called rather than what number it got.

use anyhow::{Context, Result};
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

const V4L_CLASS: &str = "/sys/class/video4linux";

const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
const V4L2_CAP_VIDEO_CAPTURE_MPLANE: u32 = 0x0000_1000;
const V4L2_CAP_VIDEO_OUTPUT_MPLANE: u32 = 0x0000_2000;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

/// `_IOR('V', 0, struct v4l2_capability)` on Linux (size = 104 = 0x68).
const VIDIOC_QUERYCAP: std::ffi::c_ulong = 0x8068_5600;
const O_NONBLOCK: i32 = 0x800;

#[repr(C)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

unsafe extern "C" {
    fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
}

/// Ask the kernel what a v4l2 node can do, without starting a stream.
/// Returns `(can_capture, can_output)`.
fn query_caps(path: &str) -> Option<(bool, bool)> {
    let file = OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(path).ok()?;
    let mut cap = V4l2Capability {
        driver: [0; 16],
        card: [0; 32],
        bus_info: [0; 32],
        version: 0,
        capabilities: 0,
        device_caps: 0,
        reserved: [0; 3],
    };
    // SAFETY: VIDIOC_QUERYCAP writes one v4l2_capability into the provided struct.
    let rc = unsafe { ioctl(file.as_raw_fd(), VIDIOC_QUERYCAP, &mut cap as *mut V4l2Capability) };
    if rc != 0 {
        return None;
    }
    let effective = if cap.capabilities & V4L2_CAP_DEVICE_CAPS != 0 {
        cap.device_caps
    } else {
        cap.capabilities
    };
    let can_capture = effective & (V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_VIDEO_CAPTURE_MPLANE) != 0;
    let can_output = effective & (V4L2_CAP_VIDEO_OUTPUT | V4L2_CAP_VIDEO_OUTPUT_MPLANE) != 0;
    Some((can_capture, can_output))
}

fn video_number(path: &str) -> u32 {
    path.rsplit("video")
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(u32::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    path: String,
    label: String,
    is_virtual: bool,
    can_capture: bool,
    can_output: bool,
}

fn pick_default_from(candidates: &[Candidate], exclude: Option<&str>) -> Option<String> {
    let mut eligible: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.can_capture && exclude != Some(c.path.as_str()))
        .collect();

    // Prefer physical capture cameras first (e.g. USB webcams), then capture-only
    // virtual cameras (e.g. Omarchy's Hardware ISP Camera relayed via v4l2-relayd
    // with exclusive_caps=1), then any remaining loopback with capture capability.
    // Idle output-only loopbacks (like Studio Camera) have can_capture == false
    // and are already excluded above.
    let tier = |c: &&Candidate| -> u8 {
        match (c.is_virtual, c.can_output) {
            (false, false) => 0,
            (true, false) => 1,
            _ => 2,
        }
    };

    eligible.sort_by(|a, b| {
        tier(a)
            .cmp(&tier(b))
            .then_with(|| video_number(&a.path).cmp(&video_number(&b.path)))
            .then_with(|| a.path.cmp(&b.path))
    });

    eligible.first().map(|c| c.path.clone())
}

/// Pick the best available input camera automatically, skipping `exclude`
/// (typically the daemon's own output loopback).
///
/// Device numbers are not stable across boots: `studio-effects-loopback.service`
/// can grab `/dev/video0` before `uvcvideo` finishes probing a USB camera, so
/// defaulting to `/dev/video0` tries to read the daemon's own empty output.
pub fn pick_default(exclude: Option<&str>) -> Result<String> {
    let entries = std::fs::read_dir(V4L_CLASS)
        .with_context(|| format!("listing {V4L_CLASS}; is this a v4l2 system?"))?;

    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = format!("/dev/{}", name.to_string_lossy());
        let Ok(label) = std::fs::read_to_string(entry.path().join("name")) else {
            continue;
        };
        let is_virtual = std::fs::canonicalize(entry.path())
            .map(|p| p.starts_with("/sys/devices/virtual"))
            .unwrap_or(false);
        let (can_capture, can_output) = query_caps(&path).unwrap_or((false, false));
        candidates.push(Candidate {
            path,
            label: label.trim().to_string(),
            is_virtual,
            can_capture,
            can_output,
        });
    }

    if let Some(chosen) = pick_default_from(&candidates, exclude) {
        return Ok(chosen);
    }

    let known = list().unwrap_or_default();
    anyhow::bail!(
        "no capture camera found automatically. Present:\n{}",
        format_known(&known)
    )
}

fn format_known(known: &[(String, String)]) -> String {
    if known.is_empty() {
        "  (none)".to_string()
    } else {
        known
            .iter()
            .map(|(dev, label)| format!("  {dev:<16} {label:?}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Resolve a device spec to a `/dev/videoN` path.
///
/// A spec is either a path, used as given, or a card label, looked up.
///
/// Numbers are not stable and cannot be configured to be. The loopback this
/// daemon writes to is created at boot by a service, so it takes whatever number
/// is free at the time: it was /dev/video51 one boot and /dev/video10 the next,
/// on the same machine with the same setup. Omarchy's own camera relay resolves
/// its sink the same way, by grepping the card labels under
/// /sys/devices/virtual/video4linux for the one it was configured with.
pub fn resolve(spec: &str) -> Result<String> {
    if spec.starts_with('/') {
        anyhow::ensure!(Path::new(spec).exists(), "no such device: {spec}");
        return Ok(spec.to_string());
    }

    let mut matches = Vec::new();
    let entries = std::fs::read_dir(V4L_CLASS)
        .with_context(|| format!("listing {V4L_CLASS}; is this a v4l2 system?"))?;

    for entry in entries.flatten() {
        let name_file = entry.path().join("name");
        let Ok(label) = std::fs::read_to_string(&name_file) else {
            continue;
        };
        if label.trim() == spec {
            matches.push(format!("/dev/{}", entry.file_name().to_string_lossy()));
        }
    }

    matches.sort_by(|a, b| video_number(a).cmp(&video_number(b)).then_with(|| a.cmp(b)));
    match matches.len() {
        1 => Ok(matches.remove(0)),
        // A capture device often exposes a second metadata node under the same
        // label. Prefer one that actually reports Video Capture, falling back
        // to the lowest-numbered node.
        n if n > 1 => {
            if let Some(pos) = matches.iter().position(|p| query_caps(p).is_some_and(|(cap, _)| cap)) {
                Ok(matches.remove(pos))
            } else {
                Ok(matches.remove(0))
            }
        }
        _ => {
            let known = list().unwrap_or_default();
            anyhow::bail!(
                "no video device is called {spec:?}. Present:\n{}",
                format_known(&known)
            )
        }
    }
}

/// Every v4l2 device and its card label, for error messages and `--list`.
pub fn list() -> Result<Vec<(String, String)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(V4L_CLASS)?.flatten() {
        if let Ok(label) = std::fs::read_to_string(entry.path().join("name")) {
            found.push((
                format!("/dev/{}", entry.file_name().to_string_lossy()),
                label.trim().to_string(),
            ));
        }
    }
    found.sort_by(|a, b| video_number(&a.0).cmp(&video_number(&b.0)).then_with(|| a.0.cmp(&b.0)));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(path: &str, label: &str, is_virtual: bool, can_capture: bool, can_output: bool) -> Candidate {
        Candidate {
            path: path.to_string(),
            label: label.to_string(),
            is_virtual,
            can_capture,
            can_output,
        }
    }

    #[test]
    fn v4l2_capability_matches_kernel_abi_size() {
        assert_eq!(std::mem::size_of::<V4l2Capability>(), 104);
    }

    #[test]
    fn auto_pick_skips_loopbacks_when_studio_camera_took_video0() {
        // Exact layout observed when studio-effects-loopback wins the boot race
        // against uvcvideo: Studio Camera is video0, Android Mirrors are video1..3,
        // the real USB webcam is video4 (capture) + video5 (metadata), and the
        // IPU7 relay is video50.
        let devs = vec![
            dev("/dev/video0", "Studio Camera", true, false, true),
            dev("/dev/video1", "Android Mirror 1", true, true, true),
            dev("/dev/video2", "Android Mirror 2", true, true, true),
            dev("/dev/video4", "FHD Camera: FHD Camera", false, true, false),
            dev("/dev/video5", "FHD Camera: FHD Camera", false, false, false),
            dev("/dev/video50", "Hardware ISP Camera", true, true, false),
        ];
        assert_eq!(pick_default_from(&devs, Some("/dev/video0")).as_deref(), Some("/dev/video4"));
    }

    #[test]
    fn auto_pick_uses_hardware_isp_relay_when_no_usb_camera_exists() {
        let devs = vec![
            dev("/dev/video0", "Studio Camera", true, false, true),
            dev("/dev/video1", "Android Mirror 1", true, true, true),
            dev("/dev/video50", "Hardware ISP Camera", true, true, false),
        ];
        assert_eq!(pick_default_from(&devs, Some("/dev/video0")).as_deref(), Some("/dev/video50"));
    }

    #[test]
    fn auto_pick_never_selects_the_output_device() {
        let devs = vec![
            dev("/dev/video0", "Studio Camera", true, true, true),
            dev("/dev/video2", "Other", true, true, true),
        ];
        assert_eq!(pick_default_from(&devs, Some("/dev/video0")).as_deref(), Some("/dev/video2"));
        assert_eq!(pick_default_from(&devs[..1], Some("/dev/video0")), None);
    }

    #[test]
    fn numeric_video_ordering_beats_lexicographic() {
        let devs = vec![
            dev("/dev/video10", "Camera B", false, true, false),
            dev("/dev/video2", "Camera A", false, true, false),
        ];
        assert_eq!(pick_default_from(&devs, None).as_deref(), Some("/dev/video2"));
    }
}
