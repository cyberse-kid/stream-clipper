//! Orquestación del trabajo completo en un hilo.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use crate::ai;
use crate::cache;
use crate::media::{Ctx, MediaError, analysis, export, ffmpeg, lol, summary};
use crate::models::{
    AnalysisRequest, ExportOptions, ExportRequest, OutputFormat, PortraitLayout, ProgressEvent,
    Stage,
};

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
    // 0. Análisis guardado de este mismo video.
    if req.use_cache
        && let Some(entry) = cache::lookup(&req.input)
        && entry.detection_fp == cache::detection_fingerprint(&req.config)
        && !entry.candidates.is_empty()
    {
        let _ = tx.send(ProgressEvent::VideoDuration(entry.duration_sec));
        let _ = tx.send(ProgressEvent::CandidatesFound(entry.candidates.clone()));
        let date = cache::format_date(entry.saved_at);
        if entry.ai_fp == cache::ai_fingerprint(&req.config) && !entry.suggestions.is_empty() {
            let _ = tx.send(ProgressEvent::Log(format!(
                "Usando análisis guardado del {date}"
            )));
            let _ = tx.send(ProgressEvent::SuggestionsReceived(entry.suggestions));
            let _ = tx.send(ProgressEvent::StageChanged(Stage::AwaitingSelection));
            return Ok(());
        }
        let _ = tx.send(ProgressEvent::Log(format!(
            "Usando candidatos guardados del {date}; solo se consulta de nuevo a la IA."
        )));
        return query_ai(
            &req.config,
            entry.duration_sec,
            &entry.candidates,
            Some(&req.input),
            tx,
            cancel,
        );
    }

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

    // 2b. Kills y muertes de League of Legends (opcional; nunca aborta el análisis).
    let mut candidates = candidates;
    if req.config.detect_lol_events {
        detect_lol_events(req, &paths, duration, &mut candidates, tx, cancel)?;
        check_cancel(cancel)?;
    }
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

    // 3. Transcripción (opcional) de los mejores candidatos.
    if req.config.transcribe {
        transcribe_candidates(&req.config, &paths, &req.input, &mut candidates, tx, cancel)?;
        check_cancel(cancel)?;
        // La UI conserva los candidatos (ya con transcripción) por si la IA falla.
        let _ = tx.send(ProgressEvent::CandidatesFound(candidates.clone()));
    }

    // 4. IA.
    query_ai(
        &req.config,
        duration,
        &candidates,
        Some(&req.input),
        tx,
        cancel,
    )
}

/// Detecta kills y muertes y las funde con los candidatos de audio. Solo la
/// cancelación es un error: si no hay K/D/A o falla algo, se sigue con el audio.
fn detect_lol_events(
    req: &AnalysisRequest,
    paths: &crate::media::FfmpegPaths,
    duration: f64,
    candidates: &mut Vec<crate::models::CandidateSegment>,
    tx: &Sender<ProgressEvent>,
    cancel: &AtomicBool,
) -> Result<(), Exit> {
    let log = |m: String| {
        let _ = tx.send(ProgressEvent::Log(m));
    };
    let _ = tx.send(ProgressEvent::StageChanged(Stage::DetectingEvents));
    let result = {
        let mut on_progress = |f: f32| {
            let f = f.clamp(0.0, 1.0);
            let _ = tx.send(ProgressEvent::Progress {
                fraction: f,
                message: format!("Detectando kills y muertes… {:.0}%", f * 100.0),
            });
        };
        let mut on_log = |m: String| {
            let _ = tx.send(ProgressEvent::Log(m));
        };
        lol::detect(
            paths,
            &req.input,
            duration,
            req.config.webcam_rect,
            req.config.lol_kda_rect,
            &mut Ctx {
                cancel,
                progress: &mut on_progress,
                log: &mut on_log,
            },
        )
    };
    let report = match result {
        Ok(r) => r,
        Err(MediaError::Cancelled) => return Err(Exit::Cancelled),
        Err(e) => {
            log(format!(
                "No se pudieron detectar kills y muertes ({e}); se continúa solo con el audio."
            ));
            return Ok(());
        }
    };
    if report.kda_rect.is_none() {
        log("No se encontró el marcador K/D/A de League of Legends (¿otro juego o HUD oculto?); se continúa solo con el audio.".to_string());
        return Ok(());
    }
    if report.events.is_empty() {
        log("Se leyó el K/D/A pero no se detectó ninguna kill ni muerte.".to_string());
        return Ok(());
    }
    log(lol::summary_line(&report));
    let audio = std::mem::take(candidates);
    *candidates = lol::merge_events_into_candidates(
        &report.events,
        audio,
        duration,
        req.config.analysis.max_clip_sec,
    );
    let _ = tx.send(ProgressEvent::CandidatesFound(candidates.clone()));
    Ok(())
}

/// Fase 1 (solo IA): repite `select_clips` con candidatos ya analizados.
pub fn spawn_ai_retry(
    duration: f64,
    config: crate::models::AppConfig,
    candidates: Vec<crate::models::CandidateSegment>,
    input: Option<std::path::PathBuf>,
    tx: Sender<ProgressEvent>,
    cancel: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let res = query_ai(
            &config,
            duration,
            &candidates,
            input.as_deref(),
            &tx,
            &cancel,
        );
        finish(res, &tx, &cancel);
    })
}

/// Guarda el análisis en la caché; los fallos solo se anotan en el registro.
fn save_cache(
    input: Option<&std::path::Path>,
    config: &crate::models::AppConfig,
    duration: f64,
    candidates: &[crate::models::CandidateSegment],
    suggestions: &[crate::models::ClipSuggestion],
    tx: &Sender<ProgressEvent>,
) {
    let Some(input) = input else {
        return;
    };
    let data = cache::SaveData {
        duration_sec: duration,
        candidates,
        suggestions,
        config,
    };
    if let Err(e) = cache::save(input, &data) {
        let _ = tx.send(ProgressEvent::Log(format!(
            "No se pudo guardar el análisis: {e}"
        )));
    }
}

/// Consulta a la IA y publica las sugerencias; termina en `AwaitingSelection`.
/// Con `input` guarda el resultado (o solo los candidatos si la IA falla).
fn query_ai(
    config: &crate::models::AppConfig,
    duration: f64,
    candidates: &[crate::models::CandidateSegment],
    input: Option<&std::path::Path>,
    tx: &Sender<ProgressEvent>,
    cancel: &AtomicBool,
) -> Result<(), Exit> {
    let _ = tx.send(ProgressEvent::StageChanged(Stage::QueryingAi));
    let _ = tx.send(ProgressEvent::Progress {
        fraction: 0.0,
        message: "Consultando a la IA…".to_string(),
    });
    let suggestions = match ai::select_clips(config, duration, candidates) {
        Ok(s) => s,
        Err(e) => {
            if !matches!(e, ai::AiError::Cancelled) {
                save_cache(input, config, duration, candidates, &[], tx);
            }
            return Err(e.into());
        }
    };
    check_cancel(cancel)?;
    save_cache(input, config, duration, candidates, &suggestions, tx);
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

/// Carpeta temporal que se borra siempre al soltarla.
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Errores que no merece la pena repetir en cada tramo.
fn is_fatal_transcription_error(e: &ai::AiError) -> bool {
    matches!(
        e,
        ai::AiError::Unauthorized
            | ai::AiError::MissingApiKey
            | ai::AiError::TranscriptionUnsupported
            | ai::AiError::InvalidConfig(_)
    )
}

/// Transcribe, de uno en uno, el audio de los `transcribe_max` candidatos con
/// más score. Los fallos nunca abortan el análisis; solo la cancelación.
fn transcribe_candidates(
    config: &crate::models::AppConfig,
    paths: &crate::media::FfmpegPaths,
    input: &std::path::Path,
    candidates: &mut [crate::models::CandidateSegment],
    tx: &Sender<ProgressEvent>,
    cancel: &AtomicBool,
) -> Result<(), Exit> {
    let log = |m: String| {
        let _ = tx.send(ProgressEvent::Log(m));
    };
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| candidates[b].score.total_cmp(&candidates[a].score));
    order.truncate(config.transcribe_max.clamp(1, 30));
    let n = order.len();
    if n == 0 {
        return Ok(());
    }

    let _ = tx.send(ProgressEvent::StageChanged(Stage::Transcribing));
    let dir = TempDir(std::env::temp_dir().join(format!("stream-clipper-{}", std::process::id())));
    if let Err(e) = fs::create_dir_all(&dir.0) {
        log(format!(
            "Se continúa sin transcripción: no se pudo crear la carpeta temporal ({e})."
        ));
        return Ok(());
    }

    let mut done = 0usize;
    let mut first_error: Option<String> = None;
    for (i, &idx) in order.iter().enumerate() {
        check_cancel(cancel)?;
        let _ = tx.send(ProgressEvent::Progress {
            fraction: i as f32 / n as f32,
            message: format!("Transcribiendo audio… {} de {}", i + 1, n),
        });
        let (id, start, end) = {
            let c = &candidates[idx];
            (c.id, c.start_sec, c.end_sec)
        };
        let audio = dir.0.join(format!("seg_{id}.ogg"));
        let extracted =
            crate::media::audio::extract_segment_audio(paths, input, start, end, &audio, cancel);
        let result = match extracted {
            Ok(()) => ai::transcribe(config, &audio, cancel).map_err(|e| (e.to_string(), e)),
            Err(MediaError::Cancelled) => {
                let _ = fs::remove_file(&audio);
                return Err(Exit::Cancelled);
            }
            Err(e) => {
                let _ = fs::remove_file(&audio);
                log(format!("No se pudo extraer el audio del tramo {id}: {e}"));
                first_error.get_or_insert_with(|| e.to_string());
                continue;
            }
        };
        let _ = fs::remove_file(&audio);
        match result {
            Ok(text) => {
                let text = text.trim();
                candidates[idx].transcript = (!text.is_empty()).then(|| text.to_string());
                done += 1;
            }
            Err((_, ai::AiError::Cancelled)) => return Err(Exit::Cancelled),
            Err((msg, e)) => {
                log(format!("No se pudo transcribir el tramo {id}: {msg}"));
                first_error.get_or_insert_with(|| msg.clone());
                if is_fatal_transcription_error(&e) {
                    break;
                }
            }
        }
    }

    if done == 0 {
        let why = first_error.unwrap_or_else(|| "sin detalles".to_string());
        log(format!("Se continúa sin transcripción: {why}"));
    } else {
        log(format!("Se transcribieron {done} de {n} tramos."));
    }
    Ok(())
}

/// Si el original tiene audio (sin él el resumen por concat no es válido).
fn ffmpeg_has_audio(paths: &crate::media::FfmpegPaths, input: &std::path::Path) -> bool {
    export::probe_streams(paths, input).is_ok_and(|(_, audio)| audio)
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
    let mut opts = ExportOptions {
        reencode: req.config.reencode_clips,
        format: req.config.output_format,
        use_gpu: req.config.use_gpu_encoder,
        webcam: req.config.webcam_rect,
        hide_webcam: req.config.hide_webcam_in_gameplay,
        layout: None,
    };
    // Diseños de retrato ya normalizados para la fuente real (uno por clip).
    let mut layouts: Vec<Option<PortraitLayout>> = vec![None; req.clips.len()];
    if opts.format == OutputFormat::VerticalWebcam {
        let src_aspect = match ffmpeg::probe_video_size(&paths, &req.input) {
            Ok((w, h)) => w as f32 / h as f32,
            Err(e) => {
                let _ = tx.send(ProgressEvent::Log(format!(
                    "No se pudo leer el tamaño del video ({e}); se asume 16:9."
                )));
                16.0 / 9.0
            }
        };
        let global = req
            .config
            .portrait_layout
            .or_else(|| {
                req.config
                    .webcam_rect
                    .and_then(crate::models::NormRect::clamped)
                    .map(|cam| PortraitLayout::default_for(Some(cam), src_aspect))
            })
            .unwrap_or_else(|| {
                let _ = tx.send(ProgressEvent::Log(
                    "Formato dividido sin webcam configurada: se exporta solo el juego, centrado a pantalla completa."
                        .to_string(),
                ));
                PortraitLayout::default_for(None, src_aspect)
            })
            .normalized(src_aspect);
        opts.layout = Some(global);
        for (i, slot) in layouts.iter_mut().enumerate() {
            let own = req.layouts.get(i).copied().flatten();
            *slot = own.map(|l| l.normalized(src_aspect));
        }
    }
    fs::create_dir_all(&req.output_dir)
        .map_err(|e| Exit::Failed(format!("No se pudo crear la carpeta de salida: {e}")))?;

    // Clips sueltos.
    let n = req.clips.len();
    let mut exported = 0usize;
    let mut exported_clips: Vec<crate::models::ExportedClip> = Vec::new();
    if req.config.export_individual {
        let _ = tx.send(ProgressEvent::StageChanged(Stage::Exporting));
        for (i, suggestion) in req.clips.iter().enumerate() {
            check_cancel(cancel)?;
            let _ = tx.send(ProgressEvent::Progress {
                fraction: i as f32 / n as f32,
                message: format!("Exportando clip {} de {}…", i + 1, n),
            });
            let result = {
                let mut log = |m: String| {
                    let _ = tx.send(ProgressEvent::Log(m));
                };
                let clip_opts = ExportOptions {
                    layout: layouts[i].or(opts.layout),
                    ..opts
                };
                export::export_clip(
                    &paths,
                    &req.input,
                    &req.output_dir,
                    req.number_offset + i + 1,
                    suggestion,
                    &clip_opts,
                    &mut Ctx {
                        cancel,
                        progress: &mut |_| {},
                        log: &mut log,
                    },
                )
            };
            match result {
                Ok(clip) => {
                    exported += 1;
                    exported_clips.push(clip.clone());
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
        // Si los clips sueltos ya están recodificados con los parámetros
        // unificados (y salieron todos), el resumen es un concat sin recodificar.
        let reuse = req.config.export_individual
            && opts.needs_reencode()
            && !exported_clips.is_empty()
            && exported_clips.len() == n
            && ffmpeg_has_audio(&paths, &req.input);
        let result = {
            let mut on_progress = |f: f32| {
                let f = f.clamp(0.0, 1.0);
                let _ = tx.send(ProgressEvent::Progress {
                    fraction: f,
                    message: format!("Creando video resumen… {:.0}%", f * 100.0),
                });
            };
            let mut log = |m: String| {
                let _ = tx.send(ProgressEvent::Log(m));
            };
            let mut ctx = Ctx {
                cancel,
                progress: &mut on_progress,
                log: &mut log,
            };
            if reuse {
                let mut sorted: Vec<&crate::models::ExportedClip> = exported_clips.iter().collect();
                sorted.sort_by(|a, b| a.suggestion.start_sec.total_cmp(&b.suggestion.start_sec));
                let files: Vec<_> = sorted.iter().map(|c| c.path.clone()).collect();
                summary::concat_clips(&paths, &files, &req.input, &req.output_dir, &mut ctx)
            } else {
                summary::build_summary(
                    &paths,
                    &req.input,
                    &req.output_dir,
                    &req.clips,
                    &layouts,
                    &opts,
                    &mut ctx,
                )
            }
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
            layouts: vec![None, None],
            number_offset: 0,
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

    /// Muestreador de RAM pico de ffmpeg (PowerShell, cada 0.5 s). Solo Windows.
    struct RamSampler {
        child: Option<std::process::Child>,
        stop: std::path::PathBuf,
        out: std::path::PathBuf,
    }

    impl RamSampler {
        fn start(tag: &str) -> Self {
            let dir = std::env::temp_dir();
            let stop = dir.join(format!("sc_bench_{tag}_stop"));
            let out = dir.join(format!("sc_bench_{tag}_peak"));
            let _ = fs::remove_file(&stop);
            let _ = fs::remove_file(&out);
            let script = format!(
                "$m=0; while(-not (Test-Path '{s}')){{ Get-Process ffmpeg -ErrorAction SilentlyContinue | ForEach-Object {{ if($_.PeakWorkingSet64 -gt $m){{$m=$_.PeakWorkingSet64}} }}; Start-Sleep -Milliseconds 500 }}; Set-Content -Path '{o}' -Value $m",
                s = stop.display(),
                o = out.display()
            );
            let child = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
            Self { child, stop, out }
        }

        /// RAM pico (MiB) del proceso ffmpeg más grande observado.
        fn finish(mut self) -> f64 {
            let _ = fs::write(&self.stop, "1");
            if let Some(mut c) = self.child.take() {
                let _ = c.wait();
            }
            let v = fs::read_to_string(&self.out)
                .ok()
                .and_then(|t| t.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            let _ = fs::remove_file(&self.stop);
            let _ = fs::remove_file(&self.out);
            v / (1024.0 * 1024.0)
        }
    }

    /// Benchmark reproducible: `cargo test --release bench_summary_vertical -- --ignored --nocapture`
    /// (en debug también vale: el coste está en ffmpeg). Origen sintético 1080p60 de 6 min.
    #[test]
    #[ignore]
    fn bench_summary_vertical() {
        let Ok(paths) = ffmpeg::resolve(None) else {
            panic!("ffmpeg no encontrado");
        };
        let src = std::env::temp_dir().join("sc_bench_src_1080p60_360s.mp4");
        if !src.is_file() {
            let ok = Command::new(&paths.ffmpeg)
                .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1920x1080:rate=60:duration=360",
                ])
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=360",
                ])
                .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "23"])
                .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest"])
                .arg(&src)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(ok, "no se pudo generar el origen sintético");
        }
        let clip = |i: usize| ClipSuggestion {
            start_sec: 10.0 + 55.0 * i as f64,
            end_sec: 40.0 + 55.0 * i as f64,
            title: format!("clip {i}"),
            reason: String::new(),
        };
        let clips: Vec<ClipSuggestion> = (0..6).map(clip).collect();
        // SC_BENCH_NOGPU=1 fuerza libx264.
        let use_gpu = std::env::var_os("SC_BENCH_NOGPU").is_none();

        // Escenario A: solo build_summary.
        let out_a = std::env::temp_dir().join("sc_bench_out_a");
        let _ = fs::remove_dir_all(&out_a);
        let sampler = RamSampler::start("a");
        let t = Instant::now();
        let r = summary::build_summary(
            &paths,
            &src,
            &out_a,
            &clips,
            &[],
            &ExportOptions {
                reencode: false,
                format: OutputFormat::VerticalBlur,
                use_gpu,
                webcam: None,
                hide_webcam: true,
                layout: None,
            },
            &mut Ctx {
                cancel: &AtomicBool::new(false),
                progress: &mut |_| {},
                log: &mut |m| println!("  log: {m}"),
            },
        );
        let secs_a = t.elapsed().as_secs_f64();
        let ram_a = sampler.finish();
        assert!(r.is_ok(), "{r:?}");
        let _ = fs::remove_dir_all(&out_a);

        // Escenario B: spawn_export con clips sueltos + resumen.
        let out_b = std::env::temp_dir().join("sc_bench_out_b");
        let _ = fs::remove_dir_all(&out_b);
        let config = AppConfig {
            export_individual: true,
            make_summary: true,
            output_format: OutputFormat::VerticalBlur,
            use_gpu_encoder: use_gpu,
            ..AppConfig::default()
        };
        let req = ExportRequest {
            input: src.clone(),
            output_dir: out_b.clone(),
            config,
            clips: clips.clone(),
            layouts: vec![None; clips.len()],
            number_offset: 0,
        };
        let sampler = RamSampler::start("b");
        let t = Instant::now();
        let (tx, rx) = mpsc::channel();
        let handle = spawn_export(req, tx, Arc::new(AtomicBool::new(false)));
        let mut ok = false;
        while let Ok(ev) = rx.recv() {
            match ev {
                ProgressEvent::Finished => {
                    ok = true;
                    break;
                }
                ProgressEvent::Failed(m) => panic!("fallo: {m}"),
                ProgressEvent::Log(m) => println!("  log: {m}"),
                _ => {}
            }
        }
        let _ = handle.join();
        let secs_b = t.elapsed().as_secs_f64();
        let ram_b = sampler.finish();
        let _ = fs::remove_dir_all(&out_b);
        assert!(ok);

        println!(
            "BENCH encoder detectado: {}",
            crate::media::encode::detect_encoder(&paths).name()
        );
        println!(
            "BENCH build_summary VerticalBlur 6x30s: {secs_a:.1} s, ffmpeg RAM pico {ram_a:.0} MiB"
        );
        println!(
            "BENCH spawn_export clips+resumen 6x30s: {secs_b:.1} s, ffmpeg RAM pico {ram_b:.0} MiB"
        );
    }
}
