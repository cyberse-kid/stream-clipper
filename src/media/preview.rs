//! Vista previa de un segmento: recorte temporal sin recodificar que se abre
//! en el reproductor de Windows (con barra) o, como alternativa, ffplay.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use super::{FfmpegPaths, MediaError, hidden_command};
use crate::models::PreviewPlayer;

/// Prefijo de la carpeta temporal de vistas previas (se le añade el pid).
const PREVIEW_DIR_PREFIX: &str = "stream-clipper-preview-";
/// Segundos extra antes y después del tramo para compensar los keyframes.
const PAD_BEFORE: f64 = 1.0;
const PAD_AFTER: f64 = 1.0;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Indica si la vista previa está disponible con el reproductor elegido.
pub fn can_preview(paths: &FfmpegPaths, player: PreviewPlayer) -> bool {
    match player {
        // ffmpeg ya está resuelto si hay `paths`; el reproductor lo pone Windows.
        PreviewPlayer::Windows => true,
        PreviewPlayer::Ffplay => paths.ffplay.is_some(),
    }
}

/// Carpeta temporal de esta ejecución.
pub fn preview_dir() -> PathBuf {
    std::env::temp_dir().join(format!("{PREVIEW_DIR_PREFIX}{}", std::process::id()))
}

/// Borra la carpeta temporal de esta ejecución (best effort).
pub fn cleanup_own() {
    let _ = std::fs::remove_dir_all(preview_dir());
}

/// Borra las carpetas temporales de vista previa de ejecuciones anteriores
/// (cualquier pid) en `base` salvo la de este proceso. Best effort.
fn cleanup_stale_in(base: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let is_preview = e
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(PREVIEW_DIR_PREFIX));
        if is_preview && path != keep && path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Borra restos de ejecuciones anteriores (al arrancar la app).
pub fn cleanup_stale() {
    cleanup_stale_in(&std::env::temp_dir(), &preview_dir());
}

fn validate_range(start_sec: f64, end_sec: f64) -> Result<(f64, f64), MediaError> {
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
    Ok((start, end_sec - start))
}

/// Argumentos de ffplay para reproducir `[start_sec, end_sec]`.
fn preview_args(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    title: &str,
) -> Result<Vec<OsString>, MediaError> {
    let (start, dur) = validate_range(start_sec, end_sec)?;
    let mut args: Vec<OsString> = Vec::new();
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

/// Extensión del temporal: mp4 si la entrada es mp4; si no, mkv.
fn temp_extension(input: &Path) -> &'static str {
    let is_mp4 = input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    if is_mp4 { "mp4" } else { "mkv" }
}

/// Argumentos de ffmpeg para recortar sin recodificar con holgura alrededor.
fn trim_args(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    output: &Path,
) -> Result<Vec<OsString>, MediaError> {
    let (start, dur) = validate_range(start_sec, end_sec)?;
    let ss = (start - PAD_BEFORE).max(0.0);
    // Si el pre-roll se recorta en 0, el tramo total sigue cubriendo hasta end + PAD_AFTER.
    let t = (start - ss) + dur + PAD_AFTER;
    let mut args: Vec<OsString> = Vec::new();
    for a in [
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-ss",
        &format!("{ss:.3}"),
        "-i",
    ] {
        args.push(a.into());
    }
    args.push(input.into());
    for a in [
        "-t",
        &format!("{t:.3}"),
        "-map",
        "0:v:0?",
        "-map",
        "0:a:0?",
        "-c",
        "copy",
        "-avoid_negative_ts",
        "make_zero",
    ] {
        args.push(a.into());
    }
    args.push(output.into());
    Ok(args)
}

/// Recorta `[start_sec, end_sec]` (con 1 s de holgura a cada lado) de `input`
/// a un archivo en `out_dir` sin recodificar y devuelve su ruta.
pub fn trim_to_temp(
    paths: &FfmpegPaths,
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    out_dir: &Path,
) -> Result<PathBuf, MediaError> {
    std::fs::create_dir_all(out_dir)?;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let output = out_dir.join(format!("preview-{n}.{}", temp_extension(input)));
    let args = trim_args(input, start_sec, end_sec, &output)?;
    let out = hidden_command(&paths.ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MediaError::Spawn {
            tool: "ffmpeg",
            source,
        })?;
    let exists = output.metadata().map(|m| m.len() > 0).unwrap_or(false);
    if !out.status.success() || !exists {
        let _ = std::fs::remove_file(&output);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: String = stderr.trim().chars().take(500).collect();
        return Err(MediaError::ProcessFailed {
            tool: "ffmpeg",
            code: out.status.code(),
            stderr: tail,
        });
    }
    Ok(output)
}

/// Abre un archivo con el programa predeterminado de Windows, sin esperar.
fn open_with_default_player(path: &Path) -> Result<(), MediaError> {
    Command::new("explorer")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|source| MediaError::Spawn {
            tool: "explorer",
            source,
        })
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

/// Abre la vista previa con el reproductor elegido. Con el reproductor de
/// Windows recorta un temporal (puede tardar), así que conviene llamarla desde
/// un hilo. Si el recorte o la apertura fallan, usa ffplay como alternativa.
pub fn open_preview(
    paths: &FfmpegPaths,
    player: PreviewPlayer,
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    title: &str,
) -> Result<(), MediaError> {
    match player {
        PreviewPlayer::Ffplay => play_segment(paths, input, start_sec, end_sec, title),
        PreviewPlayer::Windows => {
            let res = trim_to_temp(paths, input, start_sec, end_sec, &preview_dir())
                .and_then(|p| open_with_default_player(&p));
            match res {
                Ok(()) => Ok(()),
                Err(e) => play_segment(paths, input, start_sec, end_sec, title).map_err(|_| e),
            }
        }
    }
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
    fn trim_args_shape() {
        let a = trim_args(Path::new("v.mp4"), 10.0, 15.0, Path::new("o.mp4")).unwrap_or_default();
        let s: Vec<String> = a.iter().map(|x| x.to_string_lossy().into()).collect();
        assert!(s.windows(2).any(|w| w == ["-ss", "9.000"]));
        assert!(s.windows(2).any(|w| w == ["-t", "7.000"]));
        assert!(s.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(
            s.windows(2)
                .any(|w| w == ["-avoid_negative_ts", "make_zero"])
        );
        assert!(s.contains(&"0:v:0?".to_string()) && s.contains(&"0:a:0?".to_string()));
        assert_eq!(s.last().map(String::as_str), Some("o.mp4"));
        // Al inicio del video no hay pre-roll: -ss queda en 0 y la duración se ajusta.
        let a = trim_args(Path::new("v.mp4"), 0.5, 5.5, Path::new("o.mp4")).unwrap_or_default();
        let s: Vec<String> = a.iter().map(|x| x.to_string_lossy().into()).collect();
        assert!(s.windows(2).any(|w| w == ["-ss", "0.000"]));
        assert!(s.windows(2).any(|w| w == ["-t", "6.500"]));
        assert!(trim_args(Path::new("v"), 5.0, 5.0, Path::new("o")).is_err());
    }

    #[test]
    fn extension_follows_input() {
        assert_eq!(temp_extension(Path::new("a.MP4")), "mp4");
        assert_eq!(temp_extension(Path::new("a.mkv")), "mkv");
        assert_eq!(temp_extension(Path::new("a.flv")), "mkv");
        assert_eq!(temp_extension(Path::new("a")), "mkv");
    }

    #[test]
    fn no_ffplay_is_error() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        assert!(!can_preview(&paths, PreviewPlayer::Ffplay));
        assert!(can_preview(&paths, PreviewPlayer::Windows));
        let r = play_segment(&paths, Path::new("v"), 0.0, 1.0, "t");
        assert!(matches!(r, Err(MediaError::FfmpegNotFound(_))));
    }

    #[test]
    fn cleanup_stale_removes_other_pids_only() {
        let base = std::env::temp_dir().join(format!("sc_prev_clean_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let old = base.join(format!("{PREVIEW_DIR_PREFIX}1"));
        let mine = base.join(format!("{PREVIEW_DIR_PREFIX}2"));
        let other = base.join("otra-carpeta");
        for d in [&old, &mine, &other] {
            assert!(std::fs::create_dir_all(d).is_ok());
        }
        assert!(std::fs::write(old.join("x.mp4"), b"x").is_ok());
        cleanup_stale_in(&base, &mine);
        assert!(!old.exists());
        assert!(mine.exists());
        assert!(other.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn integration_trim_to_temp() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let tag = std::process::id();
        let src = std::env::temp_dir().join(format!("sc_prev_src_{tag}.mp4"));
        let made = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=25:duration=20",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=20"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "25"])
            .args(["-c:a", "aac", "-shortest"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !made {
            return;
        }
        let out_dir = std::env::temp_dir().join(format!("sc_prev_out_{tag}"));
        let res = trim_to_temp(&paths, &src, 8.0, 13.0, &out_dir);
        let Ok(path) = res else {
            let _ = std::fs::remove_file(&src);
            panic!("el recorte falló: {res:?}");
        };
        assert!(path.exists());
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("mp4"));
        let dur: f64 = hidden_command(&paths.ffprobe)
            .args(["-v", "error", "-show_entries", "format=duration"])
            .args(["-of", "default=nw=1:nk=1"])
            .arg(&path)
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(0.0);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
        // dur pedida (5) + 2 s de holgura, con ±1.5 s de tolerancia.
        assert!((dur - 7.0).abs() <= 1.5, "duración inesperada: {dur}");
    }
}
