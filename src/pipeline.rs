//! Orquestación del trabajo completo en un hilo.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use crate::ai;
use crate::media::export;
use crate::media::{MediaError, analysis, ffmpeg};
use crate::models::{JobRequest, ProgressEvent, Stage};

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

pub fn spawn_job(
    req: JobRequest,
    tx: Sender<ProgressEvent>,
    cancel: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        // Los errores de envío se ignoran: la UI puede haberse cerrado.
        match run(&req, &tx, &cancel) {
            Ok(()) => {}
            Err(Exit::Cancelled) => send_cancelled(&tx),
            Err(Exit::Failed(msg)) => {
                if cancel.load(Ordering::Relaxed) {
                    send_cancelled(&tx);
                } else {
                    let _ = tx.send(ProgressEvent::StageChanged(Stage::Failed));
                    let _ = tx.send(ProgressEvent::Failed(msg));
                }
            }
        }
    })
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

fn run(req: &JobRequest, tx: &Sender<ProgressEvent>, cancel: &AtomicBool) -> Result<(), Exit> {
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

    // 4. Exportación.
    let _ = tx.send(ProgressEvent::StageChanged(Stage::Exporting));
    fs::create_dir_all(&req.output_dir)
        .map_err(|e| Exit::Failed(format!("No se pudo crear la carpeta de salida: {e}")))?;
    let n = suggestions.len();
    let mut exported = 0usize;
    for (i, suggestion) in suggestions.iter().enumerate() {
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
            req.config.reencode_clips,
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
    if exported == 0 {
        return Err(Exit::Failed(
            "No se pudo exportar ningún clip. Revisa el registro para ver los detalles."
                .to_string(),
        ));
    }
    let _ = tx.send(ProgressEvent::Progress {
        fraction: 1.0,
        message: format!("Exportados {exported} de {n} clips."),
    });
    let _ = tx.send(ProgressEvent::StageChanged(Stage::Done));
    let _ = tx.send(ProgressEvent::Finished);
    Ok(())
}
