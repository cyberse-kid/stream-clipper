//! Recorte de clips con ffmpeg.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{FfmpegPaths, MediaError, drain_stderr, hidden_command, join_stderr};
use crate::models::{ClipSuggestion, ExportOptions, ExportedClip, OutputFormat};

/// Elige una ruta de salida que no exista todavía (`_2`, `_3`, ...).
pub(crate) fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    let mut n = 2u32;
    loop {
        let p = dir.join(format!("{stem}_{n}.{ext}"));
        if !p.exists() || n == u32::MAX {
            return p;
        }
        n += 1;
    }
}

/// Ancho y alto de la salida vertical (9:16).
const VERT_W: u32 = 1080;
const VERT_H: u32 = 1920;

/// Fragmento de `-filter_complex` que convierte `[input]` a 1080x1920 (SAR 1)
/// y lo deja en `[output]`. `prefix` hace únicas las etiquetas internas, de
/// modo que se puede usar varias veces en un mismo grafo. Devuelve `None`
/// para `OutputFormat::Original`.
///
/// - `VerticalCrop`: recorte central 9:16 válido para cualquier aspecto
///   (ancho = min(iw, ih*9/16), alto = min(ih, iw*16/9), pares).
/// - `VerticalBlur`: fondo = frame cubriendo 1080x1920, reducido a 1/4, con
///   `boxblur` y vuelto a escalar (barato); delante el frame a ancho 1080
///   centrado con `overlay`.
pub(crate) fn vertical_graph(
    format: OutputFormat,
    input: &str,
    prefix: &str,
    output: &str,
) -> Option<String> {
    let (w, h) = (VERT_W, VERT_H);
    match format {
        OutputFormat::Original => None,
        OutputFormat::VerticalCrop => Some(format!(
            "[{input}]crop=trunc(min(iw\\,ih*9/16)/2)*2:trunc(min(ih\\,iw*16/9)/2)*2,\
                 scale={w}:{h},setsar=1[{output}]"
        )),
        OutputFormat::VerticalBlur => {
            let (sw, sh) = (w / 4, h / 4);
            Some(format!(
                "[{input}]split=2[{prefix}a][{prefix}b];\
                 [{prefix}a]scale={sw}:{sh}:force_original_aspect_ratio=increase,\
                 crop={sw}:{sh},boxblur=10:2,scale={w}:{h},setsar=1[{prefix}bg];\
                 [{prefix}b]scale={w}:-2,setsar=1[{prefix}fg];\
                 [{prefix}bg][{prefix}fg]overlay=(W-w)/2:(H-h)/2,setsar=1[{output}]"
            ))
        }
    }
}

/// Grafo completo para un único clip: `[0:v]` -> `[vout]`.
pub(crate) fn video_filter(format: OutputFormat) -> Option<String> {
    vertical_graph(format, "0:v", "v", "vout")
}

/// Pregunta a ffprobe qué tipos de stream tiene el archivo: `(video, audio)`.
pub(crate) fn probe_streams(paths: &FfmpegPaths, input: &Path) -> Result<(bool, bool), MediaError> {
    let out = hidden_command(&paths.ffprobe)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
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
    let text = String::from_utf8_lossy(&out.stdout);
    let has = |kind: &str| text.lines().any(|l| l.trim() == kind);
    Ok((has("video"), has("audio")))
}

/// Exporta un clip. Si `opts.format.is_vertical()` se recodifica siempre.
pub fn export_clip(
    paths: &FfmpegPaths,
    input: &Path,
    output_dir: &Path,
    index: usize,
    suggestion: &ClipSuggestion,
    opts: &ExportOptions,
    cancel: &AtomicBool,
) -> Result<ExportedClip, MediaError> {
    if !suggestion.start_sec.is_finite() || !suggestion.end_sec.is_finite() {
        return Err(MediaError::InvalidMedia(
            "Los tiempos del clip no son válidos.".into(),
        ));
    }
    let start = suggestion.start_sec.max(0.0);
    let end = suggestion.end_sec;
    if end <= start {
        return Err(MediaError::InvalidMedia(
            "El clip debe terminar después de su inicio.".into(),
        ));
    }
    let duration = end - start;
    let reencode = opts.reencode || opts.format.is_vertical();

    let graph = if opts.format.is_vertical() {
        let (has_video, _) = probe_streams(paths, input)?;
        if !has_video {
            return Err(MediaError::InvalidMedia(
                "El archivo no tiene video; no se puede exportar en formato vertical.".into(),
            ));
        }
        video_filter(opts.format)
    } else {
        None
    };

    std::fs::create_dir_all(output_dir)?;
    let ext = if reencode {
        "mp4".to_string()
    } else {
        input
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .map(str::to_lowercase)
            .unwrap_or_else(|| "mp4".to_string())
    };
    let stem = format!("{index:02}_{}", sanitize_filename(&suggestion.title));
    let out = unique_path(output_dir, &stem, &ext);

    let mut cmd = hidden_command(&paths.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error"])
        .arg("-ss")
        .arg(format!("{start:.3}"))
        .arg("-i")
        .arg(input)
        .arg("-t")
        .arg(format!("{duration:.3}"));
    if let Some(g) = &graph {
        cmd.arg("-filter_complex")
            .arg(g)
            .args(["-map", "[vout]", "-map", "0:a:0?"]);
    } else {
        cmd.args(["-map", "0:v:0?", "-map", "0:a:0?"]);
    }
    if reencode {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-movflags",
            "+faststart",
        ]);
    } else {
        cmd.args(["-c", "copy", "-avoid_negative_ts", "make_zero"]);
    }
    cmd.arg("-y")
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|source| MediaError::Spawn {
        tool: "ffmpeg",
        source,
    })?;
    let stderr_handle = child.stderr.take().map(drain_stderr);

    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = join_stderr(stderr_handle);
            let _ = std::fs::remove_file(&out);
            return Err(MediaError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = join_stderr(stderr_handle);
                let _ = std::fs::remove_file(&out);
                return Err(MediaError::Io(e));
            }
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

    Ok(ExportedClip {
        index,
        suggestion: suggestion.clone(),
        path: out,
        duration_sec: end - start,
    })
}

fn is_reserved(name: &str) -> bool {
    let up = name.to_uppercase();
    matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((up.starts_with("COM") || up.starts_with("LPT"))
            && up.len() == 4
            && matches!(up.as_bytes()[3], b'1'..=b'9'))
}

/// Convierte un título en un nombre de archivo válido en Windows.
pub fn sanitize_filename(title: &str) -> String {
    let mut s = String::with_capacity(title.len());
    for c in title.chars() {
        if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            continue;
        }
        let c = if c.is_whitespace() { '_' } else { c };
        if c == '_' && s.ends_with('_') {
            continue;
        }
        s.push(c);
    }
    let trim = |x: &str| {
        x.trim_matches(|c: char| c == '.' || c == '_' || c == ' ')
            .to_string()
    };
    let mut s = trim(&s);
    if s.chars().count() > 60 {
        s = trim(&s.chars().take(60).collect::<String>());
    }
    if s.is_empty() {
        return "clip".to_string();
    }
    // Windows también trata "CON.txt" como reservado: se mira la parte previa al punto.
    let base = s.split('.').next().unwrap_or("");
    if is_reserved(base) {
        s = format!("clip_{s}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::OutputFormat;

    fn opts(reencode: bool) -> ExportOptions {
        ExportOptions {
            reencode,
            format: OutputFormat::Original,
        }
    }

    #[test]
    fn sanitize_basic() {
        assert_eq!(sanitize_filename("Hola  mundo"), "Hola_mundo");
        assert_eq!(sanitize_filename("a<b>c:d\"e/f\\g|h?i*j"), "abcdefghij");
        assert_eq!(
            sanitize_filename("  ..Título   épico ñandú.. "),
            "Título_épico_ñandú"
        );
        assert_eq!(sanitize_filename("a\u{0}b\tc\nd"), "abcd");
        assert_eq!(sanitize_filename("a___b"), "a_b");
    }

    #[test]
    fn sanitize_empty_and_reserved() {
        assert_eq!(sanitize_filename(""), "clip");
        assert_eq!(sanitize_filename("???"), "clip");
        assert_eq!(sanitize_filename("con"), "clip_con");
        assert_eq!(sanitize_filename("NUL"), "clip_NUL");
        assert_eq!(sanitize_filename("Com1"), "clip_Com1");
        assert_eq!(sanitize_filename("lpt9"), "clip_lpt9");
        assert_eq!(sanitize_filename("COM0"), "COM0");
        assert_eq!(sanitize_filename("console"), "console");
    }

    #[test]
    fn sanitize_length_limit() {
        let long = "ñ".repeat(100);
        assert_eq!(sanitize_filename(&long).chars().count(), 60);
        let s = format!("{}  {}", "a".repeat(59), "b".repeat(10));
        let out = sanitize_filename(&s);
        assert!(out.chars().count() <= 60);
        assert!(!out.ends_with('_'));
    }

    fn make_source(paths: &FfmpegPaths, name: &str) -> Option<PathBuf> {
        let file = std::env::temp_dir().join(format!("{name}_{}.mp4", std::process::id()));
        let st = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10:duration=6",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&file)
            .status()
            .ok()?;
        st.success().then_some(file)
    }

    #[test]
    fn integration_export() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let Some(src) = make_source(&paths, "sc_export_src") else {
            return;
        };
        let out_dir = std::env::temp_dir().join(format!("sc_export_out_{}", std::process::id()));
        let sug = ClipSuggestion {
            start_sec: 1.0,
            end_sec: 3.0,
            title: "Prueba: clip?".into(),
            reason: String::new(),
        };
        let cancel = AtomicBool::new(false);
        for reencode in [false, true] {
            let Ok(r) = export_clip(&paths, &src, &out_dir, 1, &sug, &opts(reencode), &cancel)
            else {
                panic!("export failed (reencode={reencode})");
            };
            let len = std::fs::metadata(&r.path).map(|m| m.len()).unwrap_or(0);
            assert!(len > 0);
            assert_eq!(r.duration_sec, 2.0);
        }
        let names: Vec<String> = std::fs::read_dir(&out_dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            names.contains(&"01_Prueba_clip.mp4".to_string()),
            "{names:?}"
        );
        assert!(
            names.contains(&"01_Prueba_clip_2.mp4".to_string()),
            "{names:?}"
        );

        let cancel = AtomicBool::new(true);
        let r = export_clip(&paths, &src, &out_dir, 2, &sug, &opts(true), &cancel);
        assert!(matches!(r, Err(MediaError::Cancelled)));

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn video_filter_shapes() {
        assert!(video_filter(OutputFormat::Original).is_none());
        let c = video_filter(OutputFormat::VerticalCrop).unwrap_or_default();
        assert!(c.starts_with(
            "[0:v]crop=trunc(min(iw\\,ih*9/16)/2)*2:trunc(min(ih\\,iw*16/9)/2)*2,scale=1080:1920,setsar=1"
        ));
        assert!(c.ends_with("[vout]"));
        let b = video_filter(OutputFormat::VerticalBlur).unwrap_or_default();
        assert!(b.starts_with("[0:v]split=2"));
        assert!(b.contains("boxblur"));
        assert!(b.contains("overlay=(W-w)/2:(H-h)/2"));
        assert!(b.ends_with("[vout]"));
        assert!(!b.contains(' '));
        let p = vertical_graph(OutputFormat::VerticalBlur, "3:v", "c3", "x3").unwrap_or_default();
        assert!(p.starts_with("[3:v]split=2[c3a][c3b]"));
        assert!(p.ends_with("[x3]"));
    }

    fn probe_size(paths: &FfmpegPaths, file: &Path) -> String {
        hidden_command(&paths.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height",
                "-of",
                "csv=s=x:p=0",
            ])
            .arg(file)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    #[test]
    fn integration_vertical() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let sug = ClipSuggestion {
            start_sec: 0.0,
            end_sec: 2.0,
            title: "v".into(),
            reason: String::new(),
        };
        for size in ["1280x720", "720x1280", "720x720"] {
            let src =
                std::env::temp_dir().join(format!("sc_vert_src_{}_{size}.mp4", std::process::id()));
            let ok = hidden_command(&paths.ffmpeg)
                .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
                .args(["-f", "lavfi", "-i"])
                .arg(format!("testsrc=size={size}:rate=25:duration=2"))
                .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"])
                .args(["-shortest"])
                .arg(&src)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                return;
            }
            let out_dir =
                std::env::temp_dir().join(format!("sc_vert_out_{}_{size}", std::process::id()));
            for format in [OutputFormat::VerticalCrop, OutputFormat::VerticalBlur] {
                let o = ExportOptions {
                    reencode: false,
                    format,
                };
                let Ok(r) =
                    export_clip(&paths, &src, &out_dir, 1, &sug, &o, &AtomicBool::new(false))
                else {
                    panic!("vertical export failed ({format:?}, {size})");
                };
                assert_eq!(
                    probe_size(&paths, &r.path),
                    "1080x1920",
                    "{format:?} {size}"
                );
            }
            let _ = std::fs::remove_file(&src);
            let _ = std::fs::remove_dir_all(&out_dir);
        }
    }

    #[test]
    fn invalid_times_rejected() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        let sug = ClipSuggestion {
            start_sec: 5.0,
            end_sec: 5.0,
            title: "t".into(),
            reason: String::new(),
        };
        let r = export_clip(
            &paths,
            Path::new("in.mp4"),
            Path::new("."),
            1,
            &sug,
            &opts(false),
            &AtomicBool::new(false),
        );
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
    }
}
