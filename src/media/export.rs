//! Recorte de clips con ffmpeg.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{FfmpegPaths, MediaError, drain_stderr, hidden_command, join_stderr};
use crate::models::{ClipSuggestion, ExportedClip};

/// Elige una ruta de salida que no exista todavía (`_2`, `_3`, ...).
fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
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

pub fn export_clip(
    paths: &FfmpegPaths,
    input: &Path,
    output_dir: &Path,
    index: usize,
    suggestion: &ClipSuggestion,
    reencode: bool,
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
        .arg(format!("{duration:.3}"))
        .args(["-map", "0:v:0?", "-map", "0:a:0?"]);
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
            let Ok(r) = export_clip(&paths, &src, &out_dir, 1, &sug, reencode, &cancel) else {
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
        let r = export_clip(&paths, &src, &out_dir, 2, &sug, true, &cancel);
        assert!(matches!(r, Err(MediaError::Cancelled)));

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn invalid_times_rejected() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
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
            false,
            &AtomicBool::new(false),
        );
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
    }
}
