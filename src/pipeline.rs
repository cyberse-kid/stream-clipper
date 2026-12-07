//! Orquestación del trabajo completo en un hilo.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use crate::ai;
use crate::media::{MediaError, analysis, export, ffmpeg, summary};
use crate::models::{AnalysisRequest, ExportOptions, ExportRequest, ProgressEvent, Stage};

/// Motivo por el que el trabajo termina antes de tiempo.
enum Exit {
    Cancelled,
    Failed(String),
}

impl From<MediaError> for Exit {
    fn from(e: MediaError) -> Self {
        match e {
            MediaError::Cancelled => Exit::Cancelled,
            other => Exit::Failed(other.to_string()),
        }
    }
}

impl From<ai::AiError> for Exit {
    fn from(e: ai::AiError) -> Self {
        Exit::Failed(e.to_string())
    }
}

/// Fase 1: ffmpeg, duración, análisis de audio e IA. Termina en `AwaitingSelection`.
pub fn spawn_analysis(
    req: AnalysisRequest,
    tx: Sender<ProgressEvent>,
    cancel: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let res = run_analysis(&req, &tx, &cancel);
        finish(res, &tx, &cancel);
    })
}

/// Fase 2: exporta los clips elegidos y/o el video resumen.
pub fn spawn_export(
    req: ExportRequest,
    tx: Sender<ProgressEvent>,
    cancel: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let res = run_export(&req, &tx, &cancel);
        finish(res, &tx, &cancel);
    })
}

fn finish(res: Result<(), Exit>, tx: &Sender<ProgressEvent>, cancel: &AtomicBool) {
    // Los errores de envío se ignoran: la UI puede haberse cerrado.
    match res {
        Ok(()) => {}
        Err(Exit::Cancelled) => send_cancelled(tx),
        Err(Exit::Failed(msg)) => {
            if cancel.load(Ordering::Relaxed) {
                send_cancelled(tx);
            } else {
                let _ = tx.send(ProgressEvent::StageChanged(Stage::Failed));
                let _ = tx.send(ProgressEvent::Failed(msg));
            }
        }
    }
}

fn send_cancelled(tx: &Sender<ProgressEvent>) {
    let _ = tx.send(ProgressEvent::StageChanged(Stage::Cancelled));
    let _ = tx.send(ProgressEvent::Cancelled);
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), Exit> {
    if cancel.load(Ordering::Relaxed) {
        Err(Exit::Cancelled)
    } else {
        Ok(())
    }
}

fn run_analysis(
    req: &AnalysisRequest,
    tx: &Sender<ProgressEvent>,
    cancel: &AtomicBool,
) -> Result<(), Exit> {
    // 1. ffmpeg y duración.
    let _ = tx.send(ProgressEvent::StageChanged(Stage::CheckingFfmpeg));
    let paths = ffmpeg::resolve(req.config.ffmpeg_dir.as_deref())?;
    let duration = ffmpeg::probe_duration(&paths, &req.input)?;
    let _ = tx.send(ProgressEvent::VideoDuration(duration));
    check_cancel(cancel)?;

    // 2. Análisis de audio.
    let _ = tx.send(ProgressEvent::StageChanged(Stage::Analyzing));
    let candidates = {
        let mut on_progress = |f: f32| {
            let f = f.clamp(0.0, 1.0);
            let _ = tx.send(ProgressEvent::Progress {
                fraction: f,
                message: format!("Analizando audio… {:.0}%", f * 100.0),
            });
        };
        analysis::analyze_audio(
            &paths,
            &req.input,
            duration,
            &req.config.analysis,
            cancel,
            &mut on_progress,
        )?
    };
    check_cancel(cancel)?;
    if candidates.is_empty() {
        return Err(Exit::Failed(
            "No se detectaron momentos destacados. Prueba bajar el umbral (dB) en Avanzado."
                .to_string(),
        ));
    }
    let _ = tx.send(ProgressEvent::Log(format!(
        "Se detectaron {} momentos candidatos.",
        candidates.len()
    )));
    let _ = tx.send(ProgressEvent::CandidatesFound(candidates.clone()));

    // 3. IA.
    let _ = tx.send(ProgressEvent::StageChanged(Stage::QueryingAi));
    let _ = tx.send(ProgressEvent::Progress {
        fraction: 0.0,
        message: "Consultando a la IA…".to_string(),
    });
    let suggestions = ai::select_clips(&req.config, duration, &candidates)?;
    check_cancel(cancel)?;
    if suggestions.is_empty() {
        return Err(Exit::Failed(
            "La IA no propuso ningún clip. Inténtalo de nuevo o prueba con otro modelo."
                .to_string(),
        ));
    }
    let _ = tx.send(ProgressEvent::Log(format!(
        "La IA propuso {} clips.",
        suggestions.len()
    )));
    let _ = tx.send(ProgressEvent::SuggestionsReceived(suggestions.clone()));

    let _ = tx.send(ProgressEvent::StageChanged(Stage::AwaitingSelection));
    Ok(())
}

fn run_export(
    req: &ExportRequest,
    tx: &Sender<ProgressEvent>,
    cancel: &AtomicBool,
) -> Result<(), Exit> {
    if !req.config.export_individual && !req.config.make_summary {
        return Err(Exit::Failed(
            "Marca al menos una opción: clips sueltos o video resumen".to_string(),
        ));
    }
    let paths = ffmpeg::resolve(req.config.ffmpeg_dir.as_deref())?;
    let opts = ExportOptions {
        reencode: req.config.reencode_clips,
        format: req.config.output_format,
    };
    fs::create_dir_all(&req.output_dir)
        .map_err(|e| Exit::Failed(format!("No se pudo crear la carpeta de salida: {e}")))?;

    // Clips sueltos.
    let n = req.clips.len();
    let mut exported = 0usize;
    if req.config.export_individual {
        let _ = tx.send(ProgressEvent::StageChanged(Stage::Exporting));
        for (i, suggestion) in req.clips.iter().enumerate() {
            check_cancel(cancel)?;
            let _ = tx.send(ProgressEvent::Progress {
                fraction: i as f32 / n as f32,
                message: format!("Exportando clip {} de {}…", i + 1, n),
            });
            match export::export_clip(
                &paths,
                &req.input,
                &req.output_dir,
                i + 1,
                suggestion,
                &opts,
                cancel,
            ) {
                Ok(clip) => {
                    exported += 1;
                    let _ = tx.send(ProgressEvent::ClipExported(clip));
                }
                Err(MediaError::Cancelled) => return Err(Exit::Cancelled),
                Err(e) => {
                    let _ = tx.send(ProgressEvent::Log(format!(
                        "No se pudo exportar el clip {}: {e}",
                        i + 1
                    )));
                }
            }
        }
        check_cancel(cancel)?;
        if exported == 0 && !req.config.make_summary {
            return Err(Exit::Failed(
                "No se pudo exportar ningún clip. Revisa el registro para ver los detalles."
                    .to_string(),
            ));
        }
    }

    // Video resumen.
    let mut summary_ok = false;
    if req.config.make_summary {
        let _ = tx.send(ProgressEvent::StageChanged(Stage::BuildingSummary));
        let result = {
            let mut on_progress = |f: f32| {
                let f = f.clamp(0.0, 1.0);
                let _ = tx.send(ProgressEvent::Progress {
                    fraction: f,
                    message: format!("Creando video resumen… {:.0}%", f * 100.0),
                });
            };
            summary::build_summary(
                &paths,
                &req.input,
                &req.output_dir,
                &req.clips,
                req.config.output_format,
                cancel,
                &mut on_progress,
            )
        };
        match result {
            Ok(path) => {
                summary_ok = true;
                let _ = tx.send(ProgressEvent::SummaryExported(path));
            }
            Err(MediaError::Cancelled) => return Err(Exit::Cancelled),
            Err(e) if exported > 0 => {
                let _ = tx.send(ProgressEvent::Log(format!(
                    "Aviso: no se pudo crear el video resumen: {e}"
                )));
            }
            Err(e) => {
                return Err(Exit::Failed(format!(
                    "No se pudo crear el video resumen: {e}"
                )));
            }
        }
        check_cancel(cancel)?;
    }

    let message = match (req.config.export_individual, summary_ok) {
        (true, true) => format!("Exportados {exported} de {n} clips y el video resumen."),
        (true, false) => format!("Exportados {exported} de {n} clips."),
        (false, _) => "Video resumen creado.".to_string(),
    };
    let _ = tx.send(ProgressEvent::Progress {
        fraction: 1.0,
        message,
    });
    let _ = tx.send(ProgressEvent::StageChanged(Stage::Done));
    let _ = tx.send(ProgressEvent::Finished);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AppConfig, ClipSuggestion, OutputFormat};
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn e2e_export_clips_and_summary() {
        let Ok(paths) = ffmpeg::resolve(None) else {
            return;
        };
        let pid = std::process::id();
        let src = std::env::temp_dir().join(format!("sc_e2e_src_{pid}.mp4"));
        let out_dir = std::env::temp_dir().join(format!("sc_e2e_out_{pid}"));
        let ok = Command::new(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=640x360:rate=25:duration=20",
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

        let config = AppConfig {
            export_individual: true,
            make_summary: true,
            output_format: OutputFormat::VerticalBlur,
            ..AppConfig::default()
        };
        let clip = |s: f64, e: f64, t: &str| ClipSuggestion {
            start_sec: s,
            end_sec: e,
            title: t.into(),
            reason: String::new(),
        };
        let req = ExportRequest {
            input: src.clone(),
            output_dir: out_dir.clone(),
            config,
            clips: vec![clip(2.0, 6.0, "uno"), clip(10.0, 14.0, "dos")],
        };
        let (tx, rx) = mpsc::channel();
        let handle = spawn_export(req, tx, Arc::new(AtomicBool::new(false)));

        let deadline = Instant::now() + Duration::from_secs(120);
        let (mut clips, mut summaries) = (Vec::new(), Vec::new());
        let mut finished = false;
        let mut failure = None;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(ProgressEvent::ClipExported(c)) => clips.push(c.path),
                Ok(ProgressEvent::SummaryExported(p)) => summaries.push(p),
                Ok(ProgressEvent::Finished) => {
                    finished = true;
                    break;
                }
                Ok(ProgressEvent::Failed(m)) => {
                    failure = Some(m);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if finished || failure.is_some() {
            let _ = handle.join();
        }

        let clips_ok = clips.len() == 2 && clips.iter().all(|p| p.exists());
        let summary_ok = summaries.len() == 1 && summaries[0].exists();
        let _ = fs::remove_file(&src);
        let result = (failure, finished, clips_ok, summary_ok);
        let _ = fs::remove_dir_all(&out_dir);
        assert_eq!(result, (None, true, true, true), "{clips:?} {summaries:?}");
    }
}
