//! Extracción de un fotograma suelto (para marcar la webcam en la UI).

use std::path::Path;
use std::process::Stdio;

use super::{FfmpegPaths, MediaError, hidden_command};

/// Tamaño del fotograma de vista previa.
pub const FRAME_W: usize = 640;
pub const FRAME_H: usize = 360;

/// Extrae un fotograma en el segundo `time_sec` como RGBA crudo de
/// `FRAME_W`x`FRAME_H` (se escala sin conservar el aspecto: las coordenadas
/// normalizadas siguen siendo válidas sobre el video original).
pub fn extract_frame_rgba(
    paths: &FfmpegPaths,
    input: &Path,
    time_sec: f64,
) -> Result<Vec<u8>, MediaError> {
    extract_frame_rgba_sized(paths, input, time_sec, FRAME_W, FRAME_H)
}

/// Como [`extract_frame_rgba`] pero con un tamaño de salida `w`x`h` a elegir
/// (el editor de diseño vertical pide más resolución para ganar nitidez).
pub fn extract_frame_rgba_sized(
    paths: &FfmpegPaths,
    input: &Path,
    time_sec: f64,
    w: usize,
    h: usize,
) -> Result<Vec<u8>, MediaError> {
    let out = hidden_command(&paths.ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error"])
        .arg("-ss")
        .arg(format!("{:.3}", time_sec.max(0.0)))
        .arg("-i")
        .arg(input)
        .args(["-frames:v", "1", "-an", "-vf"])
        .arg(format!("scale={w}:{h}"))
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .map_err(|source| MediaError::Spawn {
            tool: "ffmpeg",
            source,
        })?;
    if !out.status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffmpeg",
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    if out.stdout.len() != w * h * 4 {
        return Err(MediaError::InvalidMedia(
            "No se pudo leer un fotograma en ese instante.".into(),
        ));
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_frame_from_generated_video() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let src = std::env::temp_dir().join(format!("sc_frame_src_{}.mp4", std::process::id()));
        let ok = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10:duration=3",
            ])
            .args(["-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let r = extract_frame_rgba(&paths, &src, 1.0);
        let _ = std::fs::remove_file(&src);
        let Ok(rgba) = r else {
            panic!("extract failed: {r:?}");
        };
        assert_eq!(rgba.len(), FRAME_W * FRAME_H * 4);
    }
}
