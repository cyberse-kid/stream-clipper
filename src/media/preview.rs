//! Vista previa de un segmento con ffplay.

use std::path::Path;
use std::process::Stdio;

use super::{FfmpegPaths, MediaError, hidden_command};

/// Indica si la vista previa está disponible (hay ffplay).
pub fn can_preview(paths: &FfmpegPaths) -> bool {
    paths.ffplay.is_some()
}

/// Argumentos de ffplay para reproducir `[start_sec, end_sec]`.
fn preview_args(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    title: &str,
) -> Result<Vec<std::ffi::OsString>, MediaError> {
    if !start_sec.is_finite() || !end_sec.is_finite() {
        return Err(MediaError::InvalidMedia(
            "Los tiempos de la vista previa no son válidos.".into(),
        ));
    }
    let start = start_sec.max(0.0);
    if end_sec <= start {
        return Err(MediaError::InvalidMedia(
            "El clip debe terminar después de su inicio.".into(),
        ));
    }
    let dur = end_sec - start;
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    for a in [
        "-hide_banner",
        "-loglevel",
        "error",
        "-autoexit",
        "-ss",
        &format!("{start:.3}"),
        "-t",
        &format!("{dur:.3}"),
        "-window_title",
        title,
        "-x",
        "960",
        "-y",
        "540",
    ] {
        args.push(a.into());
    }
    args.push(input.into());
    Ok(args)
}

/// Lanza ffplay en segundo plano reproduciendo `[start_sec, end_sec]` de
/// `input` con `title` como título de ventana. NO espera a que termine.
///
/// Usa `CREATE_NO_WINDOW` (vía `hidden_command`): solo oculta la consola de
/// ffplay; la ventana de video SDL aparece igualmente.
pub fn play_segment(
    paths: &FfmpegPaths,
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    title: &str,
) -> Result<(), MediaError> {
    let Some(ffplay) = &paths.ffplay else {
        return Err(MediaError::FfmpegNotFound(
            "La vista previa necesita ffplay, que viene con ffmpeg. Instala el paquete completo (`winget install Gyan.FFmpeg`) o indica la carpeta de ffmpeg en la configuración.".into(),
        ));
    };
    let args = preview_args(input, start_sec, end_sec, title)?;
    let mut child = hidden_command(ffplay)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| MediaError::Spawn {
            tool: "ffplay",
            source,
        })?;
    // Recoge el proceso en un hilo mínimo para no dejar zombis/handles.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_ok() {
        let a = preview_args(Path::new("v.mp4"), 10.0, 15.5, "Mi clip").unwrap_or_default();
        let s: Vec<String> = a.iter().map(|x| x.to_string_lossy().into()).collect();
        assert!(s.windows(2).any(|w| w == ["-ss", "10.000"]));
        assert!(s.windows(2).any(|w| w == ["-t", "5.500"]));
        assert!(s.windows(2).any(|w| w == ["-window_title", "Mi clip"]));
        assert!(s.contains(&"-autoexit".to_string()));
        assert_eq!(s.last().map(String::as_str), Some("v.mp4"));
    }

    #[test]
    fn args_invalid() {
        assert!(preview_args(Path::new("v"), 5.0, 5.0, "t").is_err());
        assert!(preview_args(Path::new("v"), 6.0, 5.0, "t").is_err());
        assert!(preview_args(Path::new("v"), f64::NAN, 5.0, "t").is_err());
    }

    #[test]
    fn no_ffplay_is_error() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        assert!(!can_preview(&paths));
        let r = play_segment(&paths, Path::new("v"), 0.0, 1.0, "t");
        assert!(matches!(r, Err(MediaError::FfmpegNotFound(_))));
    }
}
