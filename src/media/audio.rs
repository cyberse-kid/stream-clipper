//! Extracción de audio ligero de un tramo (para transcribirlo).

use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::encode::run_child;
use super::{FfmpegPaths, MediaError, hidden_command};

/// Extrae `[start_sec, end_sec]` como Ogg/Opus mono a 16 kHz y 24 kb/s
/// (unos 3 KB por segundo), pensado para enviarlo a una API de transcripción.
pub fn extract_segment_audio(
    paths: &FfmpegPaths,
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    out_path: &Path,
    cancel: &AtomicBool,
) -> Result<(), MediaError> {
    if !start_sec.is_finite() || !end_sec.is_finite() || end_sec <= start_sec {
        return Err(MediaError::InvalidMedia(
            "Los tiempos del tramo no son válidos.".into(),
        ));
    }
    let start = start_sec.max(0.0);
    let duration = end_sec - start;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut cmd = hidden_command(&paths.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error"])
        .arg("-ss")
        .arg(format!("{start:.3}"))
        .arg("-t")
        .arg(format!("{duration:.3}"))
        .arg("-i")
        .arg(input)
        .args(["-vn", "-ac", "1", "-ar", "16000"])
        .args(["-c:a", "libopus", "-b:a", "24k"])
        .arg("-y")
        .arg(out_path);
    run_child(cmd, cancel, out_path, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integration_extract_small_ogg() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let pid = std::process::id();
        let src = std::env::temp_dir().join(format!("sc_audio_src_{pid}.wav"));
        let out = std::env::temp_dir().join(format!("sc_audio_out_{pid}.ogg"));
        let ok = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=40"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let cancel = AtomicBool::new(false);
        let r = extract_segment_audio(&paths, &src, 5.0, 35.0, &out, &cancel);
        let len = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        let cancelled =
            extract_segment_audio(&paths, &src, 5.0, 35.0, &out, &AtomicBool::new(true));
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
        assert!(r.is_ok(), "{r:?}");
        assert!(len > 0 && len < 200 * 1024, "tamaño {len}");
        assert!(matches!(cancelled, Err(MediaError::Cancelled)));
    }

    #[test]
    fn rejects_bad_times() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        let r = extract_segment_audio(
            &paths,
            Path::new("in.mp4"),
            10.0,
            10.0,
            Path::new("o.ogg"),
            &AtomicBool::new(false),
        );
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
    }
}
