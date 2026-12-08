//! Parámetros de codificación unificados (clips sueltos y tramos del resumen)
//! y detección del codificador H.264 por hardware.
//!
//! Todo lo que se recodifica sale con EXACTAMENTE los mismos parámetros
//! (códec, yuv420p, fps, AAC 48 kHz estéreo 160k, timescale), de modo que los
//! archivos se pueden unir después con el demuxer concat sin recodificar.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use super::export::{VerticalOpts, vertical_graph};
use super::{FfmpegPaths, MediaError, drain_stderr, hidden_command, join_stderr};
use crate::models::OutputFormat;

/// Fotogramas por segundo de todo lo que se recodifica.
pub(crate) const OUT_FPS: u32 = 30;
/// Duración del fundido de entrada/salida (video y audio), en segundos.
const FADE_SEC: f64 = 0.25;
/// Escala de tiempo de la pista de video del MP4 (igual en todos los tramos).
const VIDEO_TIMESCALE: &str = "30000";

/// Codificador H.264 disponible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    Libx264,
    Nvenc,
    Qsv,
    Amf,
}

impl Encoder {
    pub fn name(self) -> &'static str {
        match self {
            Encoder::Libx264 => "libx264",
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Qsv => "h264_qsv",
            Encoder::Amf => "h264_amf",
        }
    }

    /// Argumentos de codificación de video propios de cada codificador.
    fn video_args(self) -> &'static [&'static str] {
        match self {
            Encoder::Libx264 => &["-c:v", "libx264", "-preset", "veryfast", "-crf", "21"],
            Encoder::Nvenc => &[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-rc",
                "vbr",
                "-cq",
                "23",
                "-b:v",
                "0",
            ],
            Encoder::Qsv => &[
                "-c:v",
                "h264_qsv",
                "-preset",
                "faster",
                "-global_quality",
                "23",
            ],
            Encoder::Amf => &[
                "-c:v", "h264_amf", "-quality", "speed", "-rc", "cqp", "-qp_i", "21", "-qp_p", "23",
            ],
        }
    }
}

static DETECTED: OnceLock<Encoder> = OnceLock::new();

/// Primer codificador por hardware que funciona de verdad (prueba real de
/// 1 s a 1080x1920); si ninguno, libx264. Se calcula una sola vez por proceso.
pub fn detect_encoder(paths: &FfmpegPaths) -> Encoder {
    *DETECTED.get_or_init(|| {
        [Encoder::Nvenc, Encoder::Qsv, Encoder::Amf]
            .into_iter()
            .find(|e| probe_encoder(paths, *e))
            .unwrap_or(Encoder::Libx264)
    })
}

/// Codificador a usar según la preferencia del usuario.
pub fn pick_encoder(paths: &FfmpegPaths, use_gpu: bool) -> Encoder {
    if use_gpu {
        detect_encoder(paths)
    } else {
        Encoder::Libx264
    }
}

/// Codifica 1 s de prueba en 1080x1920 con `enc`; falso si falla o tarda >15 s.
fn probe_encoder(paths: &FfmpegPaths, enc: Encoder) -> bool {
    let child = hidden_command(&paths.ffmpeg)
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("color=c=black:s=1080x1920:r=30:d=1")
        .args(["-frames:v", "30"])
        .args(enc.video_args())
        .args(["-pix_fmt", "yuv420p", "-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(30)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Interpreta una línea de `-progress` y devuelve los microsegundos de salida.
pub(crate) fn parse_progress_us(line: &str) -> Option<i64> {
    let v = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))?;
    v.trim().parse::<i64>().ok()
}

/// Ejecuta `cmd` hasta el final vigilando la cancelación. Si `progress` es
/// `Some`, el comando debe llevar `-progress pipe:1` y se informa de los
/// segundos de salida procesados. Ante error o cancelación borra `cleanup`.
pub(crate) fn run_child(
    mut cmd: Command,
    cancel: &AtomicBool,
    cleanup: &Path,
    mut progress: Option<&mut dyn FnMut(f64)>,
) -> Result<(), MediaError> {
    cmd.stdin(Stdio::null())
        .stdout(if progress.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|source| MediaError::Spawn {
        tool: "ffmpeg",
        source,
    })?;
    let stderr_handle = child.stderr.take().map(drain_stderr);
    let out_us = Arc::new(AtomicI64::new(0));
    let reader = child.stdout.take().map(|stdout| {
        let out_us = Arc::clone(&out_us);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(us) = parse_progress_us(&line) {
                    out_us.store(us, Ordering::Relaxed);
                }
            }
        })
    });

    let outcome = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Err(MediaError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => {
                if let Some(p) = progress.as_mut() {
                    p(out_us.load(Ordering::Relaxed).max(0) as f64 / 1e6);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(MediaError::Io(e));
            }
        }
    };
    if let Some(r) = reader {
        let _ = r.join();
    }
    let err_tail = join_stderr(stderr_handle);
    match outcome {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            let _ = std::fs::remove_file(cleanup);
            Err(MediaError::ProcessFailed {
                tool: "ffmpeg",
                code: status.code(),
                stderr: err_tail,
            })
        }
        Err(e) => {
            let _ = std::fs::remove_file(cleanup);
            Err(e)
        }
    }
}

/// `-filter_complex` común a clips y tramos: normaliza fps (primero, así los
/// filtros caros procesan menos fotogramas), aplica el formato y los fundidos
/// cortos. Salidas: `[vout]` y, si hay audio, `[aout]`.
pub(crate) fn clip_filter(
    format: OutputFormat,
    vertical: VerticalOpts,
    duration: f64,
    has_audio: bool,
) -> String {
    let fade = FADE_SEC.min(duration / 3.0);
    let out_start = (duration - fade).max(0.0);
    let fades = format!("fade=t=in:st=0:d={fade:.3},fade=t=out:st={out_start:.3}:d={fade:.3}");
    let mut g = match vertical_graph(format, vertical, "vf", "v", "vn") {
        Some(v) => format!("[0:v]fps={OUT_FPS}[vf];{v};[vn]{fades}[vout]"),
        None => {
            format!("[0:v]fps={OUT_FPS},scale=trunc(iw/2)*2:trunc(ih/2)*2,setsar=1,{fades}[vout]")
        }
    };
    if has_audio {
        g.push_str(&format!(
            ";[0:a:0]aresample=48000,aformat=channel_layouts=stereo,\
             afade=t=in:st=0:d={fade:.3},afade=t=out:st={out_start:.3}:d={fade:.3}[aout]"
        ));
    }
    g
}

/// Argumentos de salida (filtro, mapas y codificación) para `enc`.
pub(crate) fn encode_args(
    enc: Encoder,
    format: OutputFormat,
    vertical: VerticalOpts,
    duration: f64,
    has_audio: bool,
) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-filter_complex".into(),
        clip_filter(format, vertical, duration, has_audio),
        "-map".into(),
        "[vout]".into(),
    ];
    if has_audio {
        a.extend(["-map".into(), "[aout]".into()]);
    }
    a.extend(enc.video_args().iter().map(|s| (*s).to_string()));
    a.extend(
        [
            "-pix_fmt",
            "yuv420p",
            "-video_track_timescale",
            VIDEO_TIMESCALE,
        ]
        .map(String::from),
    );
    if has_audio {
        a.extend(["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"].map(String::from));
    }
    a.extend(["-movflags", "+faststart"].map(String::from));
    a
}

/// Tramo a renderizar con los parámetros unificados.
pub(crate) struct Render<'a> {
    pub input: &'a Path,
    pub start: f64,
    pub duration: f64,
    pub format: OutputFormat,
    pub vertical: VerticalOpts,
    pub has_audio: bool,
    pub use_gpu: bool,
    pub out: &'a Path,
    /// Nombre corto para los mensajes de registro.
    pub label: &'a str,
}

fn run_once(
    paths: &FfmpegPaths,
    job: &Render,
    enc: Encoder,
    cancel: &AtomicBool,
    on_secs: &mut dyn FnMut(f64),
) -> Result<(), MediaError> {
    let mut cmd = hidden_command(&paths.ffmpeg);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-progress",
        "pipe:1",
        "-nostats",
    ])
    .arg("-ss")
    .arg(format!("{:.3}", job.start))
    .arg("-i")
    .arg(job.input)
    .arg("-t")
    .arg(format!("{:.3}", job.duration))
    .args(encode_args(
        enc,
        job.format,
        job.vertical,
        job.duration,
        job.has_audio,
    ))
    .arg("-y")
    .arg(job.out);
    run_child(cmd, cancel, job.out, Some(on_secs))
}

/// Renderiza un tramo. Si falla con un codificador por hardware, reintenta una
/// vez con libx264 y lo anota con `log`. `on_secs` recibe los segundos de
/// salida ya codificados.
pub(crate) fn render(
    paths: &FfmpegPaths,
    job: &Render,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(String),
    on_secs: &mut dyn FnMut(f64),
) -> Result<(), MediaError> {
    let enc = pick_encoder(paths, job.use_gpu);
    match run_once(paths, job, enc, cancel, on_secs) {
        Err(MediaError::ProcessFailed { stderr, .. }) if enc != Encoder::Libx264 => {
            let first = stderr.lines().last().unwrap_or("").to_string();
            log(format!(
                "{}: falló la codificación con {} ({first}); reintentando con libx264.",
                job.label,
                enc.name()
            ));
            run_once(paths, job, Encoder::Libx264, cancel, on_secs)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_parsing() {
        assert_eq!(parse_progress_us("out_time_us=1500000"), Some(1_500_000));
        assert_eq!(parse_progress_us("out_time_ms=42"), Some(42));
        assert_eq!(parse_progress_us("out_time_us=N/A"), None);
        assert_eq!(parse_progress_us("progress=continue"), None);
    }

    #[test]
    fn filter_shapes() {
        let g = clip_filter(OutputFormat::Original, VerticalOpts::default(), 2.0, true);
        assert!(g.starts_with("[0:v]fps=30,scale=trunc(iw/2)*2:trunc(ih/2)*2,setsar=1,fade=t=in"));
        assert!(g.contains("[0:a:0]aresample=48000"));
        assert!(g.ends_with("[aout]"));
        let g = clip_filter(
            OutputFormat::VerticalBlur,
            VerticalOpts::default(),
            30.0,
            false,
        );
        assert!(g.starts_with("[0:v]fps=30[vf];[vf]split=2"));
        assert!(g.contains("fade=t=out:st=29.750:d=0.250"));
        assert!(g.ends_with("[vout]"));
        // Clips muy cortos: el fundido se limita a 1/3 de la duración.
        assert!(
            clip_filter(OutputFormat::Original, VerticalOpts::default(), 0.6, false)
                .contains("d=0.200")
        );
    }

    #[test]
    fn encoder_args_are_consistent() {
        for enc in [Encoder::Libx264, Encoder::Nvenc, Encoder::Qsv, Encoder::Amf] {
            let a = encode_args(
                enc,
                OutputFormat::VerticalBlur,
                VerticalOpts::default(),
                10.0,
                true,
            );
            assert!(a.contains(&enc.name().to_string()));
            assert!(a.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
            assert!(a.windows(2).any(|w| w == ["-ar", "48000"]));
        }
        let a = encode_args(
            Encoder::Libx264,
            OutputFormat::Original,
            VerticalOpts::default(),
            10.0,
            false,
        );
        assert!(!a.contains(&"-c:a".to_string()));
    }
}
