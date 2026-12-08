//! Video resumen: une los clips elegidos en un solo MP4.
//!
//! Cada tramo se renderiza por separado (un solo decodificador a la vez) con
//! los parámetros unificados de `encode`, y luego se unen con el demuxer
//! concat sin recodificar. Si los clips sueltos ya están exportados con esos
//! mismos parámetros, `concat_clips` los une directamente.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};

use super::encode::{Render, render, run_child};
use super::export::{probe_streams, sanitize_filename, unique_path};
use super::{Ctx, FfmpegPaths, MediaError, hidden_command};
use crate::models::{ClipSuggestion, ExportOptions, PortraitLayout};

/// Parte del progreso reservada al paso final de concat.
const CONCAT_SHARE: f64 = 0.03;

/// Carpeta temporal oculta dentro de `output_dir`; se borra al soltarla
/// (también en error, cancelación o pánico).
struct TempDir(PathBuf);

impl TempDir {
    fn create(base: &Path) -> Result<Self, MediaError> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!(".sc_tmp_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let guard = Self(dir);
        #[cfg(windows)]
        {
            let _ = hidden_command(Path::new("attrib"))
                .arg("+h")
                .arg(&guard.0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Ok(guard)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Línea del archivo de lista de concat (comillas simples escapadas).
fn concat_line(path: &Path) -> String {
    let p = path
        .to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "'\\''");
    format!("file '{p}'\n")
}

/// Une `files` (ya codificados con parámetros idénticos) en `out` con `-c copy`.
fn concat_copy(
    paths: &FfmpegPaths,
    files: &[PathBuf],
    list_dir: &Path,
    out: &Path,
    ctx: &Ctx,
) -> Result<(), MediaError> {
    let list = list_dir.join("lista.txt");
    let text: String = files.iter().map(|f| concat_line(f)).collect();
    std::fs::write(&list, text)?;
    let mut cmd = hidden_command(&paths.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error"])
        .args(["-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-c", "copy", "-movflags", "+faststart", "-y"])
        .arg(out);
    run_child(cmd, ctx.cancel, out, None)
}

fn summary_path(input: &Path, output_dir: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .map(sanitize_filename)
        .unwrap_or_else(|| "video".to_string());
    unique_path(output_dir, &format!("resumen_{stem}"), "mp4")
}

/// Une clips ya exportados con los parámetros unificados (en el orden dado)
/// sin recodificar. Casi instantáneo. `source` solo da nombre al archivo.
pub fn concat_clips(
    paths: &FfmpegPaths,
    clips: &[PathBuf],
    source: &Path,
    output_dir: &Path,
    ctx: &mut Ctx,
) -> Result<PathBuf, MediaError> {
    if clips.is_empty() {
        return Err(MediaError::InvalidMedia(
            "No hay clips seleccionados para crear el video resumen.".into(),
        ));
    }
    if ctx.is_cancelled() {
        return Err(MediaError::Cancelled);
    }
    std::fs::create_dir_all(output_dir)?;
    let tmp = TempDir::create(output_dir)?;
    let out = summary_path(source, output_dir);
    (ctx.progress)(0.0);
    concat_copy(paths, clips, &tmp.0, &out, ctx)?;
    (ctx.progress)(1.0);
    Ok(out)
}

/// Crea un MP4 único con los `clips` en el orden de inicio.
///
/// Trabaja desde el VIDEO ORIGINAL (`input`): renderiza cada tramo por
/// separado y en secuencia (RAM baja) a una carpeta temporal oculta y los une
/// con concat sin recodificar. Siempre recodifica (H.264/AAC) para aplicar
/// `opts.format`. Progreso 0..=1 repartido por duración de cada tramo más un
/// paso final corto de concat. Devuelve la ruta del archivo.
///
/// `layouts` va en paralelo a `clips` (antes de ordenarlos): cada tramo usa su
/// diseño de retrato; `None` o un índice ausente usa `opts.layout`.
pub fn build_summary(
    paths: &FfmpegPaths,
    input: &Path,
    output_dir: &Path,
    clips: &[ClipSuggestion],
    layouts: &[Option<PortraitLayout>],
    opts: &ExportOptions,
    ctx: &mut Ctx,
) -> Result<PathBuf, MediaError> {
    if clips.is_empty() {
        return Err(MediaError::InvalidMedia(
            "No hay clips seleccionados para crear el video resumen.".into(),
        ));
    }
    let mut sorted: Vec<(usize, &ClipSuggestion)> = clips.iter().enumerate().collect();
    sorted.sort_by(|a, b| a.1.start_sec.total_cmp(&b.1.start_sec));

    let mut segments: Vec<(f64, f64, Option<PortraitLayout>)> = Vec::with_capacity(sorted.len());
    for (orig, c) in &sorted {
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
        let layout = layouts.get(*orig).copied().flatten().or(opts.layout);
        segments.push((start, c.end_sec - start, layout));
    }
    let total: f64 = segments.iter().map(|s| s.1).sum::<f64>().max(1e-6);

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
    let tmp = TempDir::create(output_dir)?;
    let out = summary_path(input, output_dir);

    let seg_share = 1.0 - CONCAT_SHARE;
    let mut done = 0.0f64;
    let mut last_reported = 0.0f32;
    let mut parts: Vec<PathBuf> = Vec::with_capacity(segments.len());
    for (i, (start, dur, layout)) in segments.iter().enumerate() {
        if ctx.is_cancelled() {
            return Err(MediaError::Cancelled);
        }
        let seg = tmp.0.join(format!("seg_{i:03}.mp4"));
        let label = format!("Tramo {} del resumen", i + 1);
        let job = Render {
            input,
            start: *start,
            duration: *dur,
            format: opts.format,
            vertical: ExportOptions {
                layout: *layout,
                ..*opts
            }
            .vertical(),
            has_audio: true,
            use_gpu: opts.use_gpu,
            out: &seg,
            label: &label,
        };
        let progress = &mut *ctx.progress;
        let mut on_secs = |secs: f64| {
            let frac = ((done + secs.min(*dur)) / total * seg_share) as f32;
            if frac - last_reported >= 0.01 {
                last_reported = frac;
                progress(frac);
            }
        };
        render(paths, &job, ctx.cancel, &mut *ctx.log, &mut on_secs)?;
        done += dur;
        parts.push(seg);
    }
    if ctx.is_cancelled() {
        return Err(MediaError::Cancelled);
    }
    concat_copy(paths, &parts, &tmp.0, &out, ctx)?;
    (ctx.progress)(1.0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::export::export_clip;
    use crate::models::OutputFormat;
    use std::sync::atomic::AtomicBool;

    fn sug(start: f64, end: f64) -> ClipSuggestion {
        ClipSuggestion {
            start_sec: start,
            end_sec: end,
            title: "t".into(),
            reason: String::new(),
        }
    }

    fn opts(format: OutputFormat, use_gpu: bool) -> ExportOptions {
        ExportOptions {
            reencode: false,
            format,
            use_gpu,
            webcam: None,
            hide_webcam: true,
            layout: None,
        }
    }

    #[test]
    fn empty_clips_rejected() {
        let paths = FfmpegPaths {
            ffmpeg: "x".into(),
            ffprobe: "x".into(),
            ffplay: None,
        };
        let cancel = AtomicBool::new(false);
        let mut ctx = Ctx {
            cancel: &cancel,
            progress: &mut |_| {},
            log: &mut |_| {},
        };
        let r = build_summary(
            &paths,
            Path::new("in.mp4"),
            Path::new("."),
            &[],
            &[],
            &opts(OutputFormat::Original, false),
            &mut ctx,
        );
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
        let r = concat_clips(&paths, &[], Path::new("in.mp4"), Path::new("."), &mut ctx);
        assert!(matches!(r, Err(MediaError::InvalidMedia(_))));
    }

    #[test]
    fn concat_line_escapes() {
        assert_eq!(
            concat_line(Path::new("C:\\a b\\it's.mp4")),
            "file 'C:/a b/it'\\''s.mp4'\n"
        );
    }

    fn probe(paths: &FfmpegPaths, file: &Path, entries: &str, of: &str) -> String {
        hidden_command(&paths.ffprobe)
            .args(["-v", "error", "-show_entries", entries, "-of", of])
            .arg(file)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }

    fn make_src(paths: &FfmpegPaths, tag: &str) -> Option<PathBuf> {
        let src = std::env::temp_dir().join(format!("sc_{tag}_src_{}.mp4", std::process::id()));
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
        ok.then_some(src)
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(".sc_tmp"))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn integration_summary() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let Some(src) = make_src(&paths, "sum") else {
            return;
        };
        let out_dir = std::env::temp_dir().join(format!("sc_sum_out_{}", std::process::id()));
        // Desordenados a propósito: se ordenan por inicio.
        let clips = [sug(12.0, 14.0), sug(2.0, 4.0), sug(6.0, 8.0)];
        for format in [OutputFormat::Original, OutputFormat::VerticalBlur] {
            let mut last = 0.0f32;
            let cancel = AtomicBool::new(false);
            let r = build_summary(
                &paths,
                &src,
                &out_dir,
                &clips,
                &[],
                &opts(format, true),
                &mut Ctx {
                    cancel: &cancel,
                    progress: &mut |p| last = p,
                    log: &mut |_| {},
                },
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
            assert!(leftovers(&out_dir).is_empty(), "temporales sin borrar");
        }
        // Cancelación: no deja parcial ni temporales.
        let before = std::fs::read_dir(&out_dir).map(|d| d.count()).unwrap_or(0);
        let cancel = AtomicBool::new(true);
        let r = build_summary(
            &paths,
            &src,
            &out_dir,
            &clips,
            &[],
            &opts(OutputFormat::Original, false),
            &mut Ctx {
                cancel: &cancel,
                progress: &mut |_| {},
                log: &mut |_| {},
            },
        );
        assert!(matches!(r, Err(MediaError::Cancelled)));
        let after = std::fs::read_dir(&out_dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(before, after);

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn integration_summary_webcam() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let src = std::env::temp_dir().join(format!("sc_sumwc_src_{}.mp4", std::process::id()));
        let made = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=1920x1080:rate=30:duration=6",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"])
            .args(["-shortest"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !made {
            return;
        }
        let out_dir = std::env::temp_dir().join(format!("sc_sumwc_out_{}", std::process::id()));
        let o = ExportOptions {
            reencode: false,
            format: OutputFormat::VerticalWebcam,
            use_gpu: false,
            webcam: Some(crate::models::NormRect::new(0.725, 0.743, 0.275, 0.257)),
            hide_webcam: true,
            layout: None,
        };
        let cancel = AtomicBool::new(false);
        let r = build_summary(
            &paths,
            &src,
            &out_dir,
            &[sug(3.0, 4.5), sug(0.5, 2.0)],
            &[
                Some(PortraitLayout {
                    cam_on_top: false,
                    ..PortraitLayout::default_for(o.webcam, 16.0 / 9.0)
                }),
                None,
            ],
            &o,
            &mut Ctx {
                cancel: &cancel,
                progress: &mut |_| {},
                log: &mut |_| {},
            },
        );
        let Ok(path) = r else {
            panic!("resumen con webcam falló: {r:?}");
        };
        let size = probe(&paths, &path, "stream=width,height", "csv=s=x:p=0");
        assert!(size.starts_with("1080x1920"), "{size}");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn integration_concat_prerendered() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            return;
        };
        let Some(src) = make_src(&paths, "cat") else {
            return;
        };
        let out_dir = std::env::temp_dir().join(format!("sc_cat_out_{}", std::process::id()));
        let o = opts(OutputFormat::VerticalBlur, true);
        let cancel = AtomicBool::new(false);
        let mut files = Vec::new();
        let mut sum = 0.0;
        for (i, (a, b)) in [(2.0, 4.0), (6.0, 9.0), (12.0, 14.0)].iter().enumerate() {
            let r = export_clip(
                &paths,
                &src,
                &out_dir,
                i + 1,
                &sug(*a, *b),
                &o,
                &mut Ctx {
                    cancel: &cancel,
                    progress: &mut |_| {},
                    log: &mut |_| {},
                },
            );
            let Ok(c) = r else {
                panic!("export_clip falló: {r:?}");
            };
            sum += c.duration_sec;
            files.push(c.path);
        }
        let started = std::time::Instant::now();
        let r = concat_clips(
            &paths,
            &files,
            &src,
            &out_dir,
            &mut Ctx {
                cancel: &cancel,
                progress: &mut |_| {},
                log: &mut |_| {},
            },
        );
        let Ok(path) = r else {
            panic!("concat falló: {r:?}");
        };
        assert!(
            started.elapsed().as_secs() < 10,
            "concat debería ser casi instantáneo"
        );
        let dur: f64 = probe(&paths, &path, "format=duration", "default=nw=1:nk=1")
            .parse()
            .unwrap_or(0.0);
        assert!((dur - sum).abs() <= 0.5, "duración {dur} vs suma {sum}");
        let size = probe(&paths, &path, "stream=width,height", "csv=s=x:p=0");
        assert!(size.starts_with("1080x1920"), "{size}");
        assert!(leftovers(&out_dir).is_empty(), "temporales sin borrar");
        // Los clips sueltos siguen ahí.
        assert!(files.iter().all(|f| f.is_file()));

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_dir_all(&out_dir);
    }
}
