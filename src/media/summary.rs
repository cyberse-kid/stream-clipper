//! Video resumen: une los clips elegidos en un solo MP4.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};

use super::export::{probe_streams, sanitize_filename, unique_path, vertical_graph};
use super::{FfmpegPaths, MediaError, drain_stderr, hidden_command, join_stderr};
use crate::models::{ClipSuggestion, OutputFormat};

/// Duración del fundido de entrada/salida de cada clip (segundos).
const FADE_SEC: f64 = 0.3;

/// Construye el `-filter_complex` para unir `segments` (duraciones en segundos)
/// con `format`. Cada entrada `i` es un `-ss -t -i` independiente.
fn build_graph(durations: &[f64], format: OutputFormat) -> String {
    let n = durations.len();
    let mut parts: Vec<String> = Vec::with_capacity(n * 3 + 1);
    for (i, dur) in durations.iter().enumerate() {
        let fade = FADE_SEC.min(dur / 3.0);
        let out_start = (dur - fade).max(0.0);
        let src = format!("{i}:v");
        let norm = match vertical_graph(format, &src, &format!("c{i}"), &format!("n{i}")) {
            Some(g) => format!("{g};[n{i}]fps=30"),
            None => format!("[{src}]scale=trunc(iw/2)*2:trunc(ih/2)*2,setsar=1,fps=30"),
        };
        parts.push(format!(
            "{norm},fade=t=in:st=0:d={fade:.3},fade=t=out:st={out_start:.3}:d={fade:.3}[v{i}]"
        ));
        parts.push(format!(
            "[{i}:a]aresample=48000,aformat=channel_layouts=stereo,\
             afade=t=in:st=0:d={fade:.3},afade=t=out:st={out_start:.3}:d={fade:.3}[a{i}]"
        ));
    }
    let inputs: String = (0..n).map(|i| format!("[v{i}][a{i}]")).collect();
    parts.push(format!("{inputs}concat=n={n}:v=1:a=1[vout][aout]"));
    parts.join(";")
}

/// Interpreta una línea de `-progress` y devuelve los microsegundos de salida.
fn parse_progress_us(line: &str) -> Option<i64> {
    let v = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))?;
    v.trim().parse::<i64>().ok()
}

/// Crea un MP4 único con los `clips` en el orden dado.
///
/// Trabaja desde el VIDEO ORIGINAL (`input`), no desde los clips exportados,
/// de modo que funciona aunque no se exporten clips individuales. Siempre
/// recodifica (H.264/AAC) para poder unir segmentos y aplicar `format`.
/// Los clips se ordenan por inicio. Cada clip es una entrada de ffmpeg con
/// búsqueda rápida (`-ss` antes de `-i`); el límite práctico es de unas
/// pocas decenas de clips (~20 es cómodo): más entradas abren más veces el
/// archivo y alargan el grafo, aunque sigue funcionando.
/// `on_progress` recibe una fracción 0.0..=1.0. Devuelve la ruta del archivo.
pub fn build_summary(
    paths: &FfmpegPaths,
    input: &Path,
    output_dir: &Path,
    clips: &[ClipSuggestion],
    format: OutputFormat,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
) -> Result<PathBuf, MediaError> {
    if clips.is_empty() {
        return Err(MediaError::InvalidMedia(
            "No hay clips seleccionados para crear el video resumen.".into(),
        ));
    }
    let mut sorted: Vec<&ClipSuggestion> = clips.iter().collect();
    sorted.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));

    let mut segments: Vec<(f64, f64)> = Vec::with_capacity(sorted.len());
    for c in &sorted {
        if !c.start_sec.is_finite() || !c.end_sec.is_finite() {
            return Err(MediaError::InvalidMedia(
                "Los tiempos de un clip no son válidos.".into(),
            ));
        }
        let start = c.start_sec.max(0.0);
        if c.end_sec <= start {
            return Err(MediaError::InvalidMedia(
                "Cada clip debe terminar después de su inicio.".into(),
            ));
        }
        segments.push((start, c.end_sec - start));
    }
    let durations: Vec<f64> = segments.iter().map(|s| s.1).collect();
    let total_us = (durations.iter().sum::<f64>() * 1_000_000.0).max(1.0);

    let (has_video, has_audio) = probe_streams(paths, input)?;
    if !has_video {
        return Err(MediaError::InvalidMedia(
            "El archivo no tiene video; no se puede crear el resumen.".into(),
        ));
    }
    if !has_audio {
        return Err(MediaError::InvalidMedia(
            "El archivo no tiene audio; el video resumen lo necesita.".into(),
        ));
    }

    std::fs::create_dir_all(output_dir)?;
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .map(sanitize_filename)
        .unwrap_or_else(|| "video".to_string());
    let out = unique_path(output_dir, &format!("resumen_{stem}"), "mp4");

    let mut cmd = hidden_command(&paths.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error"]);
    for (start, dur) in &segments {
        cmd.arg("-ss")
            .arg(format!("{start:.3}"))
            .arg("-t")
            .arg(format!("{dur:.3}"))
            .arg("-i")
            .arg(input);
    }
    cmd.arg("-filter_complex")
        .arg(build_graph(&durations, format))
        .args(["-map", "[vout]", "-map", "[aout]"])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "21",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
            "-progress",
            "pipe:1",
            "-nostats",
            "-y",
        ])
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|source| MediaError::Spawn {
        tool: "ffmpeg",
        source,
    })?;
    let stderr_handle = child.stderr.take().map(drain_stderr);
    let stdout = child.stdout.take();

    let mut last_reported = 0.0f32;
    if let Some(stdout) = stdout {
        for line in BufReader::new(stdout).lines() {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = join_stderr(stderr_handle);
                let _ = std::fs::remove_file(&out);
                return Err(MediaError::Cancelled);
            }
            let Ok(line) = line else { break };
            if let Some(us) = parse_progress_us(&line) {
                let frac = (us.max(0) as f64 / total_us).clamp(0.0, 1.0) as f32;
                if frac - last_reported >= 0.01 {
                    last_reported = frac;
                    on_progress(frac);
                }
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = join_stderr(stderr_handle);
        let _ = std::fs::remove_file(&out);
        return Err(MediaError::Cancelled);
    }
    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            let _ = join_stderr(stderr_handle);
            let _ = std::fs::remove_file(&out);
            return Err(MediaError::Io(e));
        }
    };
    let err_tail = join_stderr(stderr_handle);
    if !status.success() {
        let _ = std::fs::remove_file(&out);
        return Err(MediaError::ProcessFailed {
            tool: "ffmpeg",
            code: status.code(),
            stderr: err_tail,
        });
    }
    on_progress(1.0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sug(start: f64, end: f64) -> ClipSuggestion {
        ClipSuggestion {
            start_sec: start,
            end_sec: end,
            title: "t".into(),
            reason: String::new(),
        }
    }

    #[test]
    fn progress_parsing() {
        assert_eq!(parse_progress_us("out_time_us=1500000"), Some(1_500_000));
        assert_eq!(parse_progress_us("out_time_ms=42"), Some(42));
        assert_eq!(parse_progress_us("out_time_us=N/A"), None);
        assert_eq!(parse_progress_us("progress=continue"), None);
    }

    #[test]
    fn graph_shape() {
        let g = build_graph(&[2.0, 2.0], OutputFormat::Original);
        assert!(g.contains("[0:v]scale=trunc(iw/2)*2:trunc(ih/2)*2,setsar=1,fps=30"));
        assert!(g.contains("[1:a]aresample=48000"));
        assert!(g.ends_with("[v0][a0][v1][a1]concat=n=2:v=1:a=1[vout][aout]"));
        let g = build_graph(&[2.0], OutputFormat::VerticalCrop);
        assert!(g.contains("[0:v]crop="));
        assert!(g.contains("[n0]fps=30"));
    }

    #[test]
    fn empty_clips_rejected() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        let r = build_summary(
            &paths,
            Path::new("in.mp4"),
            Path::new("."),
            &[],
            OutputFormat::Original,
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
    }

    fn probe(paths: &FfmpegPaths, file: &Path, entries: &str, of: &str) -> String {
        hidden_command(&paths.ffprobe)
            .args(["-v", "error", "-show_entries", entries, "-of", of])
            .arg(file)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn integration_summary() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let src = std::env::temp_dir().join(format!("sc_sum_src_{}.mp4", std::process::id()));
        let ok = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=1280x720:rate=25:duration=20",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=20"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"])
            .arg("-shortest")
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let out_dir = std::env::temp_dir().join(format!("sc_sum_out_{}", std::process::id()));
        // Desordenados a propósito: se ordenan por inicio.
        let clips = [sug(12.0, 14.0), sug(2.0, 4.0), sug(6.0, 8.0)];
        for format in [OutputFormat::Original, OutputFormat::VerticalBlur] {
            let mut last = 0.0f32;
            let r = build_summary(
                &paths,
                &src,
                &out_dir,
                &clips,
                format,
                &AtomicBool::new(false),
                &mut |p| last = p,
            );
            let Ok(path) = r else {
                panic!("summary failed ({format:?}): {r:?}");
            };
            assert!(path.is_file());
            assert_eq!(last, 1.0);
            let dur: f64 = probe(&paths, &path, "format=duration", "default=nw=1:nk=1")
                .parse()
                .unwrap_or(0.0);
            assert!((dur - 6.0).abs() <= 1.0, "duración {dur} ({format:?})");
            if format.is_vertical() {
                let size = probe(&paths, &path, "stream=width,height", "csv=s=x:p=0");
                assert!(size.starts_with("1080x1920"), "{size}");
            }
        }
        // Cancelación: no deja parcial.
        let before = std::fs::read_dir(&out_dir).map(|d| d.count()).unwrap_or(0);
        let r = build_summary(
            &paths,
            &src,
            &out_dir,
            &clips,
            OutputFormat::Original,
            &AtomicBool::new(true),
            &mut |_| {},
        );
        assert!(matches!(r, Err(MediaError::Cancelled)));
        let after = std::fs::read_dir(&out_dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(before, after);

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
