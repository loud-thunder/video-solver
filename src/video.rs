use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, OnceLock};

use anyhow::{bail, Context, Result};
use image::RgbaImage;
use rayon::prelude::*;

use crate::puzzle::{PuzzleKind, PuzzleSimulation, TimingConfig};

pub const MAX_IMPORTED_VIDEO_FRAMES: usize = 300;
pub const DEFAULT_PREVIEW_MEMORY_BUDGET_MB: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormat {
    Mp4H264,
    Gif,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionPreset {
    High,
    #[default]
    Balanced,
    Compact,
}

impl CompressionPreset {
    pub fn all() -> &'static [CompressionPreset] {
        &[
            CompressionPreset::High,
            CompressionPreset::Balanced,
            CompressionPreset::Compact,
        ]
    }

    pub fn name(&self) -> &'static str {
        match self {
            CompressionPreset::High => "High Quality (CRF 18)",
            CompressionPreset::Balanced => "Balanced (CRF 24)",
            CompressionPreset::Compact => "Compact (CRF 28)",
        }
    }

    pub fn crf(&self) -> &'static str {
        match self {
            CompressionPreset::High => "18",
            CompressionPreset::Balanced => "24",
            CompressionPreset::Compact => "28",
        }
    }

    pub fn videotoolbox_quality(&self) -> &'static str {
        match self {
            CompressionPreset::High => "75",
            CompressionPreset::Balanced => "58",
            CompressionPreset::Compact => "45",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoLoopMode {
    /// Plays frames 0 -> N-1, then jumps back to 0 and repeats continuously (0 -> 100, 0 -> 100)
    ContinuousLoop,
    /// Plays frames 0 -> N-1, then reverses N-1 -> 0 and repeats (0 -> 100 -> 0)
    Bounce,
}

impl VideoLoopMode {
    #[allow(dead_code)]
    pub fn name(&self) -> &'static str {
        match self {
            VideoLoopMode::ContinuousLoop => "Continuous (0 → 100, 0 → 100)",
            VideoLoopMode::Bounce => "Bounce (0 → 100 → 0)",
        }
    }
}

#[derive(Clone)]
pub struct SourceMedia {
    pub frames: Vec<RgbaImage>,
    pub source_fps: f32,
    pub native_fps: f32,
    pub original_native_fps: f32,
    pub native_width: u32,
    pub native_height: u32,
    pub source_path: Option<PathBuf>,
    pub loop_mode: VideoLoopMode,
    pub speed: f32,
}

impl SourceMedia {
    pub fn from_image(image: RgbaImage) -> Self {
        let native_width = image.width();
        let native_height = image.height();
        Self {
            frames: vec![image],
            source_fps: 30.0,
            native_fps: 30.0,
            original_native_fps: 30.0,
            native_width,
            native_height,
            source_path: None,
            loop_mode: VideoLoopMode::ContinuousLoop,
            speed: 1.0,
        }
    }

    pub fn is_video(&self) -> bool {
        self.frames.len() > 1
    }

    pub fn width(&self) -> u32 {
        self.frames.first().map(|f| f.width()).unwrap_or(0)
    }

    pub fn height(&self) -> u32 {
        self.frames.first().map(|f| f.height()).unwrap_or(0)
    }

    pub fn total_video_frames(&self) -> usize {
        self.frames.len()
    }

    pub fn frame_index_at_time(&self, time_sec: f32) -> usize {
        let n = self.frames.len();
        if n <= 1 {
            return 0;
        }

        let effective_fps = (self.source_fps * self.speed).max(0.1);
        let raw_idx = (time_sec.max(0.0) * effective_fps).floor() as usize;

        match self.loop_mode {
            VideoLoopMode::ContinuousLoop => raw_idx % n,
            VideoLoopMode::Bounce => {
                let cycle = 2 * (n - 1);
                let pos = raw_idx % cycle;
                if pos < n {
                    pos
                } else {
                    cycle - pos
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn frame_at_time(&self, time_sec: f32) -> &RgbaImage {
        let idx = self.frame_index_at_time(time_sec);
        &self.frames[idx]
    }
}

#[derive(Debug, Clone)]
pub struct ExportJobConfig {
    pub output_path: PathBuf,
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub timing: TimingConfig,
    pub puzzle_kind: PuzzleKind,
    pub compression: CompressionPreset,
    pub use_hw_accel: bool,
}

#[derive(Clone)]
pub struct ExportProgress {
    pub current_frame: Arc<AtomicU32>,
    pub total_frames: Arc<AtomicU32>,
    pub is_cancelled: Arc<AtomicBool>,
    pub is_done: Arc<AtomicBool>,
}

impl ExportProgress {
    pub fn new(total_frames: u32) -> Self {
        Self {
            current_frame: Arc::new(AtomicU32::new(0)),
            total_frames: Arc::new(AtomicU32::new(total_frames)),
            is_cancelled: Arc::new(AtomicBool::new(false)),
            is_done: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn fraction(&self) -> f32 {
        let cur = self.current_frame.load(Ordering::Relaxed) as f32;
        let tot = self.total_frames.load(Ordering::Relaxed).max(1) as f32;
        (cur / tot).clamp(0.0, 1.0)
    }

    pub fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Relaxed);
    }
}

pub fn check_ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn check_videotoolbox_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let output = Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                text.contains("h264_videotoolbox")
            }
            _ => false,
        }
    })
}

pub fn load_video_from_path(path: &Path) -> Result<SourceMedia> {
    load_video_from_path_with_budget(path, DEFAULT_PREVIEW_MEMORY_BUDGET_MB)
}

pub fn load_video_from_path_with_budget(path: &Path, memory_budget_mb: usize) -> Result<SourceMedia> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    if ext == "gif" {
        load_gif_video(path)
    } else {
        load_ffmpeg_video(path, memory_budget_mb)
    }
}

fn load_gif_video(path: &Path) -> Result<SourceMedia> {
    let file = File::open(path)?;
    let mut decoder = gif::DecodeOptions::new();
    decoder.set_color_output(gif::ColorOutput::RGBA);
    let mut reader = decoder.read_info(file)?;

    let mut raw_frames = Vec::new();
    let mut total_delay_cs: u32 = 0;
    let mut num_delays = 0;

    while let Some(frame) = reader.read_next_frame()? {
        let w = frame.width as u32;
        let h = frame.height as u32;
        if let Some(img) = RgbaImage::from_raw(w, h, frame.buffer.to_vec()) {
            raw_frames.push(img);
            total_delay_cs += frame.delay as u32;
            num_delays += 1;
        }
    }

    if raw_frames.is_empty() {
        bail!("GIF file contains no frames: {}", path.display());
    }

    let avg_delay_cs = if num_delays > 0 {
        (total_delay_cs as f32 / num_delays as f32).max(1.0)
    } else {
        10.0
    };
    let source_fps = (100.0 / avg_delay_cs).clamp(1.0, 60.0);

    // Subsample if frames exceed MAX_IMPORTED_VIDEO_FRAMES
    let final_frames = if raw_frames.len() > MAX_IMPORTED_VIDEO_FRAMES {
        let step = raw_frames.len() as f32 / MAX_IMPORTED_VIDEO_FRAMES as f32;
        (0..MAX_IMPORTED_VIDEO_FRAMES)
            .map(|i| {
                let idx = ((i as f32 * step).round() as usize).min(raw_frames.len() - 1);
                raw_frames[idx].clone()
            })
            .collect()
    } else {
        raw_frames
    };

    let native_width = final_frames.first().map(|f| f.width()).unwrap_or(0);
    let native_height = final_frames.first().map(|f| f.height()).unwrap_or(0);
    Ok(SourceMedia {
        frames: final_frames,
        source_fps,
        native_fps: source_fps,
        original_native_fps: source_fps,
        native_width,
        native_height,
        source_path: None,
        loop_mode: VideoLoopMode::ContinuousLoop,
        speed: 1.0,
    })
}

fn probe_video(path: &Path) -> Result<(u32, u32, f32, f32)> {
    // ffprobe -v error -select_streams v:0 -show_entries stream=width,height,r_frame_rate,duration -of csv=p=0:s=x <path>
    let output = Command::new("ffprobe")
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height,r_frame_rate,duration",
            "-of", "csv=p=0:s=x",
        ])
        .arg(path)
        .output()
        .context("Failed to run ffprobe. Is ffmpeg installed?")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<&str> = stdout.trim().split('x').collect();
    if parts.len() >= 3 {
        let w: u32 = parts[0].trim().parse().unwrap_or(640);
        let h: u32 = parts[1].trim().parse().unwrap_or(480);

        // r_frame_rate can be "30/1" or "29.97" or "24/1"
        let rate_str = parts[2].trim();
        let fps = if let Some((num, den)) = rate_str.split_once('/') {
            let n: f32 = num.parse().unwrap_or(30.0);
            let d: f32 = den.parse().unwrap_or(1.0);
            (n / d.max(0.001)).clamp(1.0, 120.0)
        } else {
            rate_str.parse().unwrap_or(30.0)
        };

        let duration = if parts.len() >= 4 {
            parts[3].trim().parse().unwrap_or(5.0)
        } else {
            5.0
        };

        return Ok((w, h, fps, duration));
    }

    // Fallback: default probe
    Ok((640, 480, 30.0, 5.0))
}

fn compute_preview_params(
    w: u32,
    h: u32,
    native_fps: f32,
    duration_sec: f32,
    memory_budget_mb: usize,
) -> (u32, u32, f32, usize) {
    let budget_bytes = (memory_budget_mb.max(64) as u64) * 1024 * 1024;
    let native_fps_clamped = native_fps.clamp(1.0, 60.0);
    let duration = duration_sec.max(0.1);
    let estimated_frames = (duration * native_fps_clamped).round().max(1.0) as u64;
    let full_frame_bytes = (w as u64) * (h as u64) * 4;

    if full_frame_bytes * estimated_frames <= budget_bytes {
        let max_frames = (budget_bytes / full_frame_bytes.max(1)).max(1) as usize;
        return (w, h, native_fps_clamped, max_frames);
    }

    // Try downscaling resolution first (down to min 240p) while keeping native_fps
    let target_frame_bytes = budget_bytes / estimated_frames.max(1);
    let scale = ((target_frame_bytes as f64) / (full_frame_bytes as f64)).sqrt();
    let min_scale = (240.0 / (h.max(1) as f64)).min(1.0);
    let clamped_scale = scale.clamp(min_scale, 1.0);

    let mut preview_w = ((w as f64 * clamped_scale).round() as u32).max(2);
    let mut preview_h = ((h as f64 * clamped_scale).round() as u32).max(2);
    if preview_w % 2 != 0 {
        preview_w = (preview_w - 1).max(2);
    }
    if preview_h % 2 != 0 {
        preview_h = (preview_h - 1).max(2);
    }

    let preview_frame_bytes = (preview_w as u64) * (preview_h as u64) * 4;
    let max_frames = (budget_bytes / preview_frame_bytes.max(1)).max(1) as usize;
    let target_fps = if (max_frames as u64) < estimated_frames {
        (max_frames as f32 / duration).clamp(1.0, native_fps_clamped)
    } else {
        native_fps_clamped
    };

    (preview_w, preview_h, target_fps, max_frames)
}

fn load_ffmpeg_video(path: &Path, memory_budget_mb: usize) -> Result<SourceMedia> {
    let (w, h, native_fps, duration_sec) = probe_video(path).unwrap_or((640, 480, 30.0, 5.0));
    let native_fps_clamped = native_fps.clamp(1.0, 60.0);
    let (preview_w, preview_h, target_fps, max_frames) =
        compute_preview_params(w, h, native_fps, duration_sec, memory_budget_mb);

    let mut child = Command::new("ffmpeg")
        .args([
            "-i",
        ])
        .arg(path)
        .args([
            "-vf", &format!("fps={}", target_fps),
            "-f", "rawvideo",
            "-pix_fmt", "rgba",
            "-s", &format!("{}x{}", preview_w, preview_h),
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Failed to spawn ffmpeg to decode video")?;

    let mut stdout = child.stdout.take().context("Failed to open ffmpeg stdout")?;
    let frame_bytes = (preview_w * preview_h * 4) as usize;
    let mut frames = Vec::new();

    loop {
        let mut buf = vec![0u8; frame_bytes];
        if stdout.read_exact(&mut buf).is_ok() {
            if let Some(img) = RgbaImage::from_raw(preview_w, preview_h, buf) {
                frames.push(img);
                if frames.len() >= max_frames {
                    break;
                }
            } else {
                break;
            }
        } else {
            break;
        }
    }

    let _ = child.kill();
    let _ = child.wait();

    if frames.is_empty() {
        bail!("Failed to decode any video frames from {}", path.display());
    }

    Ok(SourceMedia {
        frames,
        source_fps: target_fps,
        native_fps: native_fps_clamped,
        original_native_fps: native_fps_clamped,
        native_width: w,
        native_height: h,
        source_path: Some(path.to_path_buf()),
        loop_mode: VideoLoopMode::ContinuousLoop,
        speed: 1.0,
    })
}

pub fn export_video(
    image: &RgbaImage,
    config: &ExportJobConfig,
    progress: ExportProgress,
) -> Result<()> {
    let media = SourceMedia::from_image(image.clone());
    export_video_media(&media, config, progress)
}

struct VideoFrameStreamer {
    path: PathBuf,
    width: u32,
    height: u32,
    fps: f32,
    child: Option<std::process::Child>,
    stdout: Option<std::process::ChildStdout>,
    current_idx: usize,
    current_frame: Option<RgbaImage>,
}

impl VideoFrameStreamer {
    fn new(path: PathBuf, width: u32, height: u32, fps: f32) -> Result<Self> {
        let mut streamer = Self {
            path,
            width,
            height,
            fps: fps.max(1.0),
            child: None,
            stdout: None,
            current_idx: 0,
            current_frame: None,
        };
        streamer.spawn_ffmpeg()?;
        streamer.advance_one()?;
        Ok(streamer)
    }

    fn spawn_ffmpeg(&mut self) -> Result<()> {
        self.kill_ffmpeg();
        let mut child = Command::new("ffmpeg")
            .args(["-i"])
            .arg(&self.path)
            .args([
                "-vf", &format!("fps={}", self.fps),
                "-f", "rawvideo",
                "-pix_fmt", "rgba",
                "-s", &format!("{}x{}", self.width, self.height),
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to spawn ffmpeg for streaming export")?;
        let stdout = child.stdout.take().context("Failed to open ffmpeg stdout")?;
        self.child = Some(child);
        self.stdout = Some(stdout);
        Ok(())
    }

    fn kill_ffmpeg(&mut self) {
        self.stdout = None;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn advance_one(&mut self) -> Result<()> {
        let frame_bytes = (self.width * self.height * 4) as usize;
        let mut buf = vec![0u8; frame_bytes];
        let read_ok = if let Some(stdout) = self.stdout.as_mut() {
            stdout.read_exact(&mut buf).is_ok()
        } else {
            false
        };
        if read_ok {
            if let Some(img) = RgbaImage::from_raw(self.width, self.height, buf) {
                self.current_frame = Some(img);
                return Ok(());
            }
        }
        // EOF reached: loop from the beginning
        self.spawn_ffmpeg()?;
        let mut loop_buf = vec![0u8; frame_bytes];
        if let Some(stdout) = self.stdout.as_mut() {
            stdout
                .read_exact(&mut loop_buf)
                .context("Failed to read frame from looped ffmpeg stream")?;
        }
        self.current_frame = Some(
            RgbaImage::from_raw(self.width, self.height, loop_buf)
                .context("Failed to construct RgbaImage from ffmpeg stream")?,
        );
        Ok(())
    }

    fn frame_at_time(&mut self, time_sec: f32) -> Result<(usize, &RgbaImage)> {
        let target_idx = (time_sec.max(0.0) * self.fps).floor() as usize;
        while self.current_idx < target_idx {
            self.advance_one()?;
            self.current_idx += 1;
        }
        let img = self
            .current_frame
            .as_ref()
            .context("Streamer has no current frame")?;
        Ok((self.current_idx, img))
    }
}

impl Drop for VideoFrameStreamer {
    fn drop(&mut self) {
        self.kill_ffmpeg();
    }
}

pub fn export_video_media(
    media: &SourceMedia,
    config: &ExportJobConfig,
    progress: ExportProgress,
) -> Result<()> {
    if media.frames.is_empty() {
        bail!("No source frames provided for export");
    }

    let even_w = if config.width % 2 != 0 { config.width - 1 } else { config.width };
    let even_h = if config.height % 2 != 0 { config.height - 1 } else { config.height };

    let can_stream = media.source_path.is_some()
        && media.loop_mode == VideoLoopMode::ContinuousLoop
        && (media.speed - 1.0).abs() < f32::EPSILON;

    let mut streamer = if can_stream {
        let path = media.source_path.as_ref().unwrap().clone();
        let stream_fps = media.native_fps.min(config.timing.fps as f32).max(1.0);
        Some(VideoFrameStreamer::new(path, even_w, even_h, stream_fps)?)
    } else {
        None
    };

    let adjusted_media = if streamer.is_some() {
        SourceMedia {
            frames: Vec::new(),
            source_fps: media.native_fps,
            native_fps: media.native_fps,
            original_native_fps: media.original_native_fps,
            native_width: even_w,
            native_height: even_h,
            source_path: media.source_path.clone(),
            loop_mode: media.loop_mode,
            speed: media.speed,
        }
    } else {
        // Resize/crop all source media frames if necessary
        let processed_frames: Vec<RgbaImage> = media.frames.iter().map(|frame| {
            let working_img = if frame.width() != config.width || frame.height() != config.height {
                image::imageops::resize(
                    frame,
                    config.width,
                    config.height,
                    image::imageops::FilterType::Lanczos3,
                )
            } else {
                frame.clone()
            };

            if even_w != working_img.width() || even_h != working_img.height() {
                image::imageops::crop_imm(&working_img, 0, 0, even_w, even_h).to_image()
            } else {
                working_img
            }
        }).collect();

        SourceMedia {
            frames: processed_frames,
            source_fps: media.source_fps,
            native_fps: media.native_fps,
            original_native_fps: media.original_native_fps,
            native_width: even_w,
            native_height: even_h,
            source_path: media.source_path.clone(),
            loop_mode: media.loop_mode,
            speed: media.speed,
        }
    };

    let first_img = if let Some(ref mut s) = streamer {
        s.frame_at_time(0.0)?.1.clone()
    } else {
        adjusted_media.frames[0].clone()
    };

    let mut sim = config.puzzle_kind.create_simulation(
        &first_img,
        config.timing.effective_complexity(),
        config.timing.seed,
    );

    let total_frames = config.timing.total_frames();
    progress.total_frames.store(total_frames, Ordering::Relaxed);

    match config.format {
        VideoFormat::Mp4H264 => export_mp4(
            &mut sim,
            &config.timing,
            &adjusted_media,
            even_w,
            even_h,
            streamer.as_mut(),
            &config.output_path,
            config.compression,
            config.use_hw_accel,
            &progress,
        ),
        VideoFormat::Gif => export_gif(
            &mut sim,
            &config.timing,
            &adjusted_media,
            even_w,
            even_h,
            streamer.as_mut(),
            &config.output_path,
            &progress,
        ),
    }
}

fn export_mp4(
    sim: &mut Box<dyn PuzzleSimulation>,
    timing: &TimingConfig,
    media: &SourceMedia,
    w: u32,
    h: u32,
    mut streamer: Option<&mut VideoFrameStreamer>,
    output_path: &Path,
    compression: CompressionPreset,
    use_hw_accel: bool,
    progress: &ExportProgress,
) -> Result<()> {
    let fps = timing.fps;
    let total_frames = timing.total_frames();

    let hw_accel = use_hw_accel && check_videotoolbox_available();
    let video_size = format!("{}x{}", w, h);
    let fps_str = fps.to_string();

    let mut args = vec![
        "-y",
        "-f", "rawvideo",
        "-pixel_format", "rgba",
        "-video_size", &video_size,
        "-framerate", &fps_str,
        "-i", "-",
    ];

    if hw_accel {
        args.extend([
            "-c:v", "h264_videotoolbox",
            "-pix_fmt", "yuv420p",
            "-q:v", compression.videotoolbox_quality(),
            "-movflags", "+faststart",
        ]);
    } else {
        args.extend([
            "-c:v", "libx264",
            "-pix_fmt", "yuv420p",
            "-preset", "fast",
            "-crf", compression.crf(),
            "-movflags", "+faststart",
        ]);
    }

    let mut child = Command::new("ffmpeg")
        .args(&args)
        .arg(output_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn ffmpeg. Is ffmpeg installed and in PATH?")?;

    let mut stdin = child.stdin.take().context("Failed to open ffmpeg stdin")?;
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        })
    });
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(12);

    let writer_handle = std::thread::spawn(move || -> Result<()> {
        for raw_frame in rx {
            stdin
                .write_all(&raw_frame)
                .context("Failed to write frame to ffmpeg")?;
        }
        drop(stdin);
        Ok(())
    });

    const BATCH_SIZE: usize = 16;
    let mut last_media_idx = usize::MAX;
    let mut f = 0u32;
    let mut render_err: Option<anyhow::Error> = None;

    while f < total_frames {
        if progress.is_cancelled.load(Ordering::Relaxed) {
            drop(tx);
            let _ = child.kill();
            let _ = writer_handle.join();
            bail!("Export cancelled by user");
        }

        let time_sec = f as f32 / timing.fps as f32;
        let batch_media_idx = if let Some(ref mut s) = streamer {
            let (idx, img) = s.frame_at_time(time_sec)?;
            if idx != last_media_idx {
                sim.update_source(img);
                last_media_idx = idx;
            }
            idx
        } else {
            let idx = media.frame_index_at_time(time_sec);
            if idx != last_media_idx {
                sim.update_source(&media.frames[idx]);
                last_media_idx = idx;
            }
            idx
        };

        // Collect a batch of consecutive frames sharing the same source media frame
        let mut batch_indices = Vec::with_capacity(BATCH_SIZE);
        let stream_fps = streamer.as_ref().map(|s| s.fps);
        while f < total_frames && batch_indices.len() < BATCH_SIZE {
            let t = f as f32 / timing.fps as f32;
            let next_idx = if let Some(sfps) = stream_fps {
                (t.max(0.0) * sfps).floor() as usize
            } else {
                media.frame_index_at_time(t)
            };
            if next_idx != batch_media_idx {
                break;
            }
            batch_indices.push(f);
            f += 1;
        }

        let sim_ref: &dyn PuzzleSimulation = sim.as_ref();
        let rendered_batch: Vec<Vec<u8>> = batch_indices
            .into_par_iter()
            .map(|frame_idx| {
                let mut frame_buf = RgbaImage::new(w, h);
                match timing.playback_state_at_frame(frame_idx) {
                    crate::puzzle::PlaybackPhase::Solve(p) => {
                        sim_ref.render_frame(p, &mut frame_buf)
                    }
                    crate::puzzle::PlaybackPhase::Hold => {
                        sim_ref.render_frame(1.0, &mut frame_buf)
                    }
                    crate::puzzle::PlaybackPhase::Rollback(p) => {
                        sim_ref.render_rollback_frame(p, &mut frame_buf)
                    }
                }
                frame_buf.into_raw()
            })
            .collect();

        for raw_frame in rendered_batch {
            if progress.is_cancelled.load(Ordering::Relaxed) {
                drop(tx);
                let _ = child.kill();
                let _ = writer_handle.join();
                bail!("Export cancelled by user");
            }
            if tx.send(raw_frame).is_err() {
                render_err = Some(anyhow::anyhow!("ffmpeg writer thread terminated unexpectedly"));
                break;
            }
        }

        if render_err.is_some() {
            break;
        }

        progress.current_frame.store(f, Ordering::Relaxed);
    }

    drop(tx);
    let writer_res = writer_handle
        .join()
        .map_err(|_| anyhow::anyhow!("ffmpeg writer thread panicked"))?;

    if let Some(err) = render_err {
        let _ = child.kill();
        return Err(err);
    }
    writer_res?;

    let status = child.wait()?;
    let stderr_output = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if !status.success() {
        bail!("ffmpeg exited with non-zero status: {} ({})", status, stderr_output.trim());
    }

    progress.is_done.store(true, Ordering::Relaxed);
    Ok(())
}

fn export_gif(
    sim: &mut Box<dyn PuzzleSimulation>,
    timing: &TimingConfig,
    media: &SourceMedia,
    w_u32: u32,
    h_u32: u32,
    mut streamer: Option<&mut VideoFrameStreamer>,
    output_path: &Path,
    progress: &ExportProgress,
) -> Result<()> {
    let w = w_u32 as u16;
    let h = h_u32 as u16;
    let total_frames = timing.total_frames();

    let file = File::create(output_path)?;
    let mut encoder = gif::Encoder::new(file, w, h, &[])?;
    encoder.set_repeat(gif::Repeat::Infinite)?;

    let mut frame_buf = RgbaImage::new(w as u32, h as u32);
    let delay_centisec = ((100.0 / timing.fps as f32).round().max(1.0)) as u16;
    let mut last_media_idx = usize::MAX;

    for f in 0..total_frames {
        if progress.is_cancelled.load(Ordering::Relaxed) {
            bail!("Export cancelled by user");
        }

        let time_sec = f as f32 / timing.fps as f32;
        if let Some(ref mut s) = streamer {
            let (media_idx, img) = s.frame_at_time(time_sec)?;
            if media_idx != last_media_idx {
                sim.update_source(img);
                last_media_idx = media_idx;
            }
        } else {
            let media_idx = media.frame_index_at_time(time_sec);
            if media_idx != last_media_idx {
                sim.update_source(&media.frames[media_idx]);
                last_media_idx = media_idx;
            }
        }

        match timing.playback_state_at_frame(f) {
            crate::puzzle::PlaybackPhase::Solve(p) => sim.render_frame(p, &mut frame_buf),
            crate::puzzle::PlaybackPhase::Hold => sim.render_frame(1.0, &mut frame_buf),
            crate::puzzle::PlaybackPhase::Rollback(p) => sim.render_rollback_frame(p, &mut frame_buf),
        }

        let mut pixels = frame_buf.as_raw().clone();
        let mut frame = gif::Frame::from_rgba_speed(w, h, &mut pixels, 10);
        frame.delay = delay_centisec;
        encoder.write_frame(&frame)?;

        progress.current_frame.store(f + 1, Ordering::Relaxed);
    }

    progress.is_done.store(true, Ordering::Relaxed);
    Ok(())
}
