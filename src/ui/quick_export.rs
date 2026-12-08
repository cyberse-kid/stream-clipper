//! Exportación vertical rápida de un solo clip desde la revisión.
//!
//! Corre en un trabajo aparte (canal y cancelación propios) que no toca
//! `Stage`, la lista de revisión, las selecciones ni la config guardada.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::StreamClipperApp;
use crate::models::{ExportRequest, OutputFormat, ProgressEvent};
use crate::pipeline;

/// Exportación rápida en curso.
pub(super) struct QuickJob {
    pub idx: usize,
    pub started: Instant,
    rx: Receiver<ProgressEvent>,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
    path: Option<PathBuf>,
    last_error: Option<String>,
}

/// Resultado por clip (índice de la lista de revisión).
#[derive(Debug, Clone)]
pub(super) enum QuickResult {
    Done(PathBuf),
    Failed(String),
}

#[derive(Default)]
pub(super) struct QuickState {
    pub job: Option<QuickJob>,
    pub results: HashMap<usize, QuickResult>,
}

impl QuickState {
    /// Cancela el trabajo y espera brevemente a que el hilo mate ffmpeg.
    pub fn shutdown(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !job.handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

impl StreamClipperApp {
    /// Descarta trabajo y resultados rápidos (la lista de revisión cambia).
    pub(super) fn reset_quick_export(&mut self) {
        if let Some(job) = self.quick.job.take() {
            // Solo se pide cancelar; el hilo termina por su cuenta.
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.quick.results.clear();
    }

    pub(super) fn quick_export_busy(&self) -> bool {
        self.quick.job.is_some()
    }

    pub(super) fn cancel_quick_export(&mut self) {
        if let Some(job) = &self.quick.job {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Exporta el clip `i` en vertical sin tocar nada más.
    pub(super) fn start_quick_export(&mut self, i: usize) {
        if self.quick.job.is_some() {
            return;
        }
        let (Some(input), Some(output_dir), Some(clip)) = (
            self.input.clone(),
            self.output_dir.clone(),
            self.review.get(i),
        ) else {
            return;
        };
        let mut suggestion = clip.suggestion.clone();
        let title = suggestion.title.trim();
        suggestion.title = if title.is_empty() {
            format!("Clip {}", i + 1)
        } else {
            title.to_string()
        };
        let own_layout = clip.layout;

        let mut config = self.config.clone();
        config.export_individual = true;
        config.make_summary = false;
        if own_layout.is_some() {
            config.output_format = OutputFormat::VerticalWebcam;
        } else if !config.output_format.is_vertical() {
            config.output_format = if config.webcam_rect.is_some() {
                OutputFormat::VerticalWebcam
            } else {
                OutputFormat::VerticalBlur
            };
        }
        let req = ExportRequest {
            input,
            output_dir,
            config,
            clips: vec![suggestion],
            layouts: vec![own_layout],
            number_offset: i,
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = pipeline::spawn_export(req, tx, Arc::clone(&cancel));
        self.quick.results.remove(&i);
        self.quick.job = Some(QuickJob {
            idx: i,
            started: Instant::now(),
            rx,
            cancel,
            handle,
            path: None,
            last_error: None,
        });
        self.push_log(format!("Exportación vertical rápida del clip #{}.", i + 1));
    }

    /// Recoge los eventos del trabajo rápido.
    pub(super) fn poll_quick_export(&mut self) {
        let Some(job) = &mut self.quick.job else {
            return;
        };
        let idx = job.idx;
        let mut logs: Vec<String> = Vec::new();
        // Resultado final: Some(Ok(ruta)) / Some(Err(msg)) / None = sigue.
        let mut outcome: Option<Result<PathBuf, String>> = None;
        loop {
            match job.rx.try_recv() {
                Ok(ProgressEvent::ClipExported(c)) => {
                    logs.push(format!("Clip exportado: {}", c.path.display()));
                    job.path = Some(c.path);
                }
                Ok(ProgressEvent::Log(l)) => {
                    if l.starts_with("No se pudo exportar") {
                        job.last_error = Some(l.clone());
                    }
                    logs.push(l);
                }
                Ok(ProgressEvent::Finished) => {
                    outcome = Some(job.path.clone().ok_or_else(|| {
                        job.last_error
                            .clone()
                            .unwrap_or_else(|| "No se generó el archivo.".to_string())
                    }));
                }
                Ok(ProgressEvent::Failed(msg)) => outcome = Some(Err(msg)),
                Ok(ProgressEvent::Cancelled) => outcome = Some(Err("Cancelado.".to_string())),
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if outcome.is_none() {
                        outcome = Some(job.path.clone().ok_or_else(|| {
                            job.last_error
                                .clone()
                                .unwrap_or_else(|| "La exportación terminó sin resultado.".into())
                        }));
                    }
                    break;
                }
            }
        }
        for l in logs {
            self.push_log(l);
        }
        if let Some(res) = outcome {
            self.quick.job = None;
            match res {
                Ok(path) => {
                    self.push_log(format!("Vertical rápido listo: {}", path.display()));
                    self.quick.results.insert(idx, QuickResult::Done(path));
                }
                Err(e) => {
                    self.push_log(format!("Error en exportación rápida: {e}"));
                    self.quick.results.insert(idx, QuickResult::Failed(e));
                }
            }
        }
    }
}
