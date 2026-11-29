use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DmaPlane {
    pub fd: i32,
    pub stride: u32,
    pub offset: u64,
}

#[repr(C)]
#[derive(Default)]
struct NativeUpdate {
    sample: *mut c_void,
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    planes: [DmaPlane; 2],
    matrix: u32,
    full_range: u32,
    chroma_cosited: u32,
    transfer: u32,
    primaries: u32,
    display_aspect: f64,
    position: f64,
    duration: f64,
    playing: i32,
    ended: i32,
    error: *const c_char,
    decoder: *const c_char,
    decoder_device: *const c_char,
    hardware_decoder: i32,
}

unsafe extern "C" {
    fn cinema_gst_init(message: *mut c_char, size: usize) -> c_int;
    fn cinema_media_open(
        path: *const c_char,
        volume: f64,
        message: *mut c_char,
        size: usize,
    ) -> *mut c_void;
    fn cinema_media_free(media: *mut c_void);
    fn cinema_media_set_playing(
        media: *mut c_void,
        playing: c_int,
        position: *mut f64,
        message: *mut c_char,
        size: usize,
    ) -> c_int;
    fn cinema_media_seek(media: *mut c_void, nanoseconds: i64) -> c_int;
    fn cinema_media_set_volume(media: *mut c_void, volume: f64);
    fn cinema_media_poll(media: *mut c_void, update: *mut NativeUpdate);
    fn cinema_sample_free(sample: *mut c_void);
}

struct Sample(NonNull<c_void>);

impl Drop for Sample {
    fn drop(&mut self) {
        unsafe { cinema_sample_free(self.0.as_ptr()) }
    }
}

/// An unmapped V4L2 capture buffer. Its GstSample keeps the decoder from
/// reusing the DMA-BUF while the renderer samples it. The XR loop waits for the
/// preceding Vulkan fence before polling media or executing a seek/open command.
pub struct VideoFrame {
    _sample: Sample,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: [DmaPlane; 2],
    pub matrix: u32,
    pub full_range: bool,
    pub chroma_cosited: bool,
    pub transfer: u32,
    pub primaries: u32,
    pub display_aspect: f32,
}

impl VideoFrame {
    fn from_update(u: &NativeUpdate) -> Option<Self> {
        NonNull::new(u.sample).map(|sample| Self {
            _sample: Sample(sample),
            width: u.width,
            height: u.height,
            fourcc: u.fourcc,
            modifier: u.modifier,
            planes: u.planes,
            matrix: u.matrix,
            full_range: u.full_range != 0,
            chroma_cosited: u.chroma_cosited != 0,
            transfer: u.transfer,
            primaries: u.primaries,
            display_aspect: u.display_aspect as f32,
        })
    }
}

#[derive(Default)]
pub struct MediaUpdate {
    pub frame: Option<VideoFrame>,
    pub position: f64,
    pub duration: Option<f64>,
    pub playing: bool,
    pub ended: bool,
    pub error: Option<String>,
    pub decoder: Option<DecoderInfo>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct DecoderInfo {
    pub factory: String,
    pub hardware: bool,
    pub device: Option<String>,
}

struct Pipeline(NonNull<c_void>);

impl Drop for Pipeline {
    fn drop(&mut self) {
        unsafe { cinema_media_free(self.0.as_ptr()) }
    }
}

pub struct Media {
    pipeline: Option<Pipeline>,
    volume: f64,
}

fn message(buffer: &[c_char]) -> String {
    // Every native error branch writes a NUL-terminated message into this buffer.
    unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

impl Media {
    pub fn new() -> Result<Self, String> {
        let mut error = [0; 1024];
        if unsafe { cinema_gst_init(error.as_mut_ptr(), error.len()) } == 0 {
            return Err(message(&error));
        }
        Ok(Self {
            pipeline: None,
            volume: 1.0,
        })
    }

    pub fn open(&mut self, path: &Path) -> Result<(), String> {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        if !path.is_file() {
            return Err("Please select a local video file".into());
        }
        let filename = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        // Close the old hardware session before allocating the next one.
        self.pipeline = None;
        let mut error = [0; 1024];
        let raw = unsafe {
            cinema_media_open(
                filename.as_ptr(),
                self.volume,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let pipeline = NonNull::new(raw).ok_or_else(|| message(&error))?;
        self.pipeline = Some(Pipeline(pipeline));
        Ok(())
    }

    pub fn close(&mut self) {
        self.pipeline = None;
    }

    fn handle(&self) -> Result<*mut c_void, String> {
        self.pipeline
            .as_ref()
            .map(|p| p.0.as_ptr())
            .ok_or_else(|| "No video is open".into())
    }

    pub fn set_playing(&mut self, playing: bool) -> Result<f64, String> {
        let mut error = [0; 1024];
        let mut position = 0.0;
        if unsafe {
            cinema_media_set_playing(
                self.handle()?,
                playing.into(),
                &mut position,
                error.as_mut_ptr(),
                error.len(),
            )
        } == 0
        {
            return Err(message(&error));
        }
        Ok(position)
    }

    pub fn seek(&mut self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() || seconds < 0.0 || seconds >= i64::MAX as f64 * 1e-9 {
            return Err("Invalid playback position".into());
        }
        if unsafe { cinema_media_seek(self.handle()?, (seconds * 1e9).round() as i64) } == 0 {
            return Err("This video cannot seek at the requested time".into());
        }
        Ok(())
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<(), String> {
        if !(0.0..=1.0).contains(&volume) {
            return Err("Volume must be between 0 and 1".into());
        }
        if let Some(p) = &self.pipeline {
            unsafe { cinema_media_set_volume(p.0.as_ptr(), volume) };
        }
        self.volume = volume;
        Ok(())
    }

    pub fn poll(&mut self) -> MediaUpdate {
        let Some(pipeline) = &self.pipeline else {
            return MediaUpdate::default();
        };
        let mut native = NativeUpdate::default();
        unsafe { cinema_media_poll(pipeline.0.as_ptr(), &mut native) };
        let mut update = MediaUpdate {
            position: native.position,
            duration: (native.duration >= 0.0).then_some(native.duration),
            playing: native.playing != 0,
            ended: native.ended != 0,
            ..MediaUpdate::default()
        };
        if !native.decoder.is_null() {
            update.decoder = Some(DecoderInfo {
                factory: unsafe { CStr::from_ptr(native.decoder) }
                    .to_string_lossy()
                    .into_owned(),
                hardware: native.hardware_decoder != 0,
                device: (!native.decoder_device.is_null()).then(|| unsafe {
                    CStr::from_ptr(native.decoder_device)
                        .to_string_lossy()
                        .into_owned()
                }),
            });
        }
        if !native.error.is_null() {
            update.error = Some(
                unsafe { CStr::from_ptr(native.error) }
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        update.frame = VideoFrame::from_update(&native);
        update
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        process::Command,
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wait_for(media: &mut Media, predicate: impl Fn(&MediaUpdate) -> bool) -> MediaUpdate {
        let start = Instant::now();
        loop {
            let update = media.poll();
            assert!(update.error.is_none(), "{:?}", update.error);
            if predicate(&update) {
                return update;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "playback timed out at {} seconds",
                update.position
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    // Run on a V4L2 decode target with XR_CINEMA_AUDIO_SINK=fakesink.
    #[test]
    #[ignore = "requires ffmpeg, V4L2 H264 decoder and NV12 DMA-BUF export"]
    fn video_playback() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp =
            TempDir(std::env::temp_dir().join(format!("xr-cinema-{}-{nonce}", std::process::id())));
        fs::create_dir(&temp.0).unwrap();
        let clip = temp.0.join("影院 #1.mkv");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=96x64:rate=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440",
                "-t",
                "3",
                "-vf",
                "setsar=4/3",
                "-c:v",
                "libx264",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-c:a",
                "libvorbis",
            ])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success());

        let mut media = Media::new().unwrap();
        assert!(media.set_playing(true).is_err());
        media.set_volume(0.5).unwrap();
        assert!(media.set_volume(f64::NAN).is_err());
        media.open(&clip).unwrap();
        let first = wait_for(&mut media, |u| u.frame.is_some() && u.duration.is_some());
        assert!(first.playing);
        assert!((first.duration.unwrap() - 3.0).abs() < 0.15);
        let first_frame = first.frame.unwrap();
        assert_eq!((first_frame.width, first_frame.height), (96, 64));
        assert!((first_frame.display_aspect - 2.0).abs() < 0.01);
        assert_eq!(first_frame.fourcc, u32::from_le_bytes(*b"NV12"));
        assert_eq!(first_frame.modifier, 0);
        for plane in &first_frame.planes {
            assert!(plane.stride >= 96);
            assert!(unsafe { libc::fcntl(plane.fd, libc::F_GETFD) } >= 0);
        }
        drop(first_frame);

        wait_for(&mut media, |u| u.position >= 0.2);
        media.set_playing(false).unwrap();
        thread::sleep(Duration::from_millis(170));
        let paused = media.poll();
        thread::sleep(Duration::from_millis(200));
        assert!(!paused.playing && (media.poll().position - paused.position).abs() < 0.03);
        media.seek(2.0).unwrap();
        let after_seek = wait_for(&mut media, |u| {
            u.frame.is_some() && (u.position - 2.0).abs() < 0.15
        });
        assert!(!after_seek.playing);
        assert!(after_seek.frame.is_some());
        drop(after_seek);
        media.set_playing(true).unwrap();
        let ended = wait_for(&mut media, |u| u.ended);
        assert!(!ended.playing && ended.position > 2.8);
        media.set_playing(true).unwrap();
        wait_for(&mut media, |u| {
            u.playing && u.position < 1.0 && u.frame.is_some()
        });

        let broken = temp.0.join("broken.webm");
        fs::write(&broken, b"uncodable video").unwrap();
        if media.open(&broken).is_ok() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while media.poll().error.is_none() {
                assert!(Instant::now() < deadline, "missing decoder error");
                thread::sleep(Duration::from_millis(10));
            }
        }
        media.open(&clip).unwrap();
        wait_for(&mut media, |u| u.frame.is_some());
    }
}
