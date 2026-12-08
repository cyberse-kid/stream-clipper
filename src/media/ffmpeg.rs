//! Localización de ffmpeg/ffprobe y sondeo de duración.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::{FfmpegPaths, MediaError, hidden_command};

const NOT_FOUND_HINT: &str = "Instálalo con `winget install Gyan.FFmpeg` o indica la carpeta que contiene ffmpeg y ffprobe en la configuración.";

fn exe_name(tool: &str) -> String {
    if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_string()
    }
}

fn runs_ok(path: &Path) -> bool {
    hidden_command(path)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn find_tool(tool: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let name = exe_name(tool);
    dirs.iter()
        .map(|d| d.join(&name))
        .find(|p| p.is_file() && runs_ok(p))
}

/// ffplay es opcional: primero junto a ffmpeg y luego en el resto de `dirs`.
fn find_ffplay(ffmpeg: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    let name = exe_name("ffplay");
    let beside = ffmpeg.parent().map(|d| d.join(&name));
    beside
        .into_iter()
        .chain(dirs.iter().map(|d| d.join(&name)))
        .find(|p| p.is_file())
}

/// Busca ffmpeg y ffprobe: primero en `custom_dir`, luego en el PATH.
pub fn resolve(custom_dir: Option<&Path>) -> Result<FfmpegPaths, MediaError> {
    let (dirs, origin): (Vec<PathBuf>, String) = match custom_dir {
        Some(d) => (vec![d.to_path_buf()], format!("la carpeta {}", d.display())),
        None => {
            let dirs = std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default();
            (dirs, "el PATH del sistema".to_string())
        }
    };
    let ffmpeg = find_tool("ffmpeg", &dirs);
    let ffprobe = find_tool("ffprobe", &dirs);
    match (ffmpeg, ffprobe) {
        (Some(ffmpeg), Some(ffprobe)) => {
            let ffplay = find_ffplay(&ffmpeg, &dirs);
            Ok(FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay,
            })
        }
        (a, b) => {
            let mut missing = Vec::new();
            if a.is_none() {
                missing.push(exe_name("ffmpeg"));
            }
            if b.is_none() {
                missing.push(exe_name("ffprobe"));
            }
            Err(MediaError::FfmpegNotFound(format!(
                "No se encontró {} en {origin}. {NOT_FOUND_HINT}",
                missing.join(" ni ")
            )))
        }
    }
}

/// Ancho y alto en píxeles del primer stream de video (ffprobe).
pub fn probe_video_size(paths: &FfmpegPaths, input: &Path) -> Result<(u32, u32), MediaError> {
    let out = hidden_command(&paths.ffprobe)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=s=x:p=0",
        ])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| MediaError::Spawn {
            tool: "ffprobe",
            source,
        })?;
    if !out.status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffprobe",
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    parse_size(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
        MediaError::InvalidMedia("No se pudo leer el tamaño del video del archivo.".into())
    })
}

/// Interpreta `1920x1080` (primera línea no vacía).
fn parse_size(text: &str) -> Option<(u32, u32)> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut parts = line.split('x');
    let w = parts.next()?.trim().parse::<u32>().ok()?;
    let h = parts.next()?.trim().parse::<u32>().ok()?;
    (w > 0 && h > 0).then_some((w, h))
}

/// Duración del vídeo en segundos (ffprobe).
pub fn probe_duration(paths: &FfmpegPaths, input: &Path) -> Result<f64, MediaError> {
    let out = hidden_command(&paths.ffprobe)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| MediaError::Spawn {
            tool: "ffprobe",
            source,
        })?;
    if !out.status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffprobe",
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or_else(|| {
            MediaError::InvalidMedia(
                "No se pudo leer la duración del archivo. ¿Está dañado o no es un video?".into(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("1920x1080\n"), Some((1920, 1080)));
        assert_eq!(parse_size("\n 640x360 \r\n"), Some((640, 360)));
        assert_eq!(parse_size("0x1080"), None);
        assert_eq!(parse_size("abc"), None);
        assert_eq!(parse_size(""), None);
    }
}
