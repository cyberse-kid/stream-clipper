//! Interfaz de usuario (egui).

mod candidates;
mod layout_editor;
mod main_panel;
mod quick_export;
mod results;
mod review;
mod settings;
mod timeline;
mod webcam;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::media::FfmpegPaths;
use crate::models::{
    AnalysisRequest, AppConfig, CandidateSegment, ExportedClip, ProgressEvent, ReviewClip, Stage,
};
use crate::{ai, config, media, pipeline};

const MAX_LOG_LINES: usize = 200;
const REPAINT_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq)]
enum FfmpegStatus {
    Checking,
    Ok,
    Missing(String),
}

/// Resultado de "Probar conexión".
#[derive(Debug, Clone, PartialEq)]
enum ConnTest {
    Running,
    Ok,
    Failed(String),
}

/// Lista de modelos cargada desde el proveedor (botón "Cargar modelos").
#[derive(Default)]
struct ModelList {
    items: Vec<String>,
    rx: Option<Receiver<Result<Vec<String>, String>>>,
    error: Option<String>,
}

impl ModelList {
    fn loading(&self) -> bool {
        self.rx.is_some()
    }

    /// Recoge el resultado del hilo, si ya llegó.
    fn poll(&mut self) {
        let Some(rx) = &self.rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(items)) => {
                self.items = items;
                self.error = None;
                self.rx = None;
            }
            Ok(Err(e)) => {
                self.error = Some(e);
                self.rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.error = Some("La carga de modelos falló.".to_string());
                self.rx = None;
            }
        }
    }
}

struct Job {
    rx: Receiver<ProgressEvent>,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

pub struct StreamClipperApp {
    config: AppConfig,
    /// Aviso no crítico (p. ej. config no cargada, error al guardar).
    notice: Option<String>,
    /// Resultado de "Guardar configuración": Ok(mensaje) / Err(mensaje).
    save_result: Option<Result<String, String>>,
    input: Option<PathBuf>,
    output_dir: Option<PathBuf>,

    ffmpeg_status: FfmpegStatus,
    ffmpeg_rx: Option<Receiver<Result<FfmpegPaths, String>>>,
    /// Rutas de ffmpeg ya resueltas (para vista previa).
    ffmpeg_paths: Option<FfmpegPaths>,

    conn_test: Option<ConnTest>,
    conn_rx: Option<Receiver<Result<(), String>>>,
    show_key: bool,

    job: Option<Job>,
    stage: Stage,
    fraction: f32,
    message: String,
    video_duration: Option<f64>,
    candidates: usize,
    clips: Vec<ExportedClip>,
    log: VecDeque<String>,
    error: Option<String>,
    started_at: Option<Instant>,
    /// Clips propuestos por la IA, editables antes de exportar.
    review: Vec<ReviewClip>,
    /// Ruta del video resumen exportado.
    summary: Option<PathBuf>,
    /// Error de la última vista previa.
    preview_error: Option<String>,
    /// Clip cuya vista previa se está preparando y canal del resultado.
    preview_busy: Option<usize>,
    preview_rx: Option<Receiver<Result<(), String>>>,
    /// Candidatos (con transcripciones) del video actual, para reintentar la IA.
    saved_candidates: Vec<CandidateSegment>,
    /// Duración del video al que pertenecen `saved_candidates`.
    saved_duration: f64,
    /// Estado de "momentos detectados" y del formulario de clip manual.
    manual: candidates::ManualUi,
    chat_models: ModelList,
    transcription_models: ModelList,
    /// Ventana "Configurar webcam".
    webcam: webcam::WebcamUi,
    /// Ventana "Diseño vertical".
    layout_editor: layout_editor::LayoutEditor,
    /// Análisis guardado del video elegido (fecha y huellas).
    cache_meta: Option<CacheMeta>,
    /// Forzar el análisis completo ignorando lo guardado.
    ignore_cache: bool,
    /// Exportación vertical rápida de un clip (paralela a la revisión).
    quick: quick_export::QuickState,
}

/// Datos mínimos de la entrada de caché del video elegido.
struct CacheMeta {
    saved_at: u64,
    detection_fp: String,
    ai_fp: String,
}

impl StreamClipperApp {
    pub fn new(_cc: &eframe::CreationContext) -> Self {
        let (config, notice) = match config::load() {
            Ok(c) => (c, None),
            Err(e) => (
                AppConfig::default(),
                Some(format!(
                    "No se pudo cargar la configuración ({e}). Se usan los valores por defecto."
                )),
            ),
        };
        let output_dir = config.last_output_dir.clone();
        let mut app = Self {
            config,
            notice,
            save_result: None,
            input: None,
            output_dir,
            ffmpeg_status: FfmpegStatus::Checking,
            ffmpeg_rx: None,
            ffmpeg_paths: None,
            conn_test: None,
            conn_rx: None,
            show_key: false,
            job: None,
            stage: Stage::Idle,
            fraction: 0.0,
            message: String::new(),
            video_duration: None,
            candidates: 0,
            clips: Vec::new(),
            log: VecDeque::new(),
            error: None,
            started_at: None,
            review: Vec::new(),
            summary: None,
            preview_error: None,
            preview_busy: None,
            preview_rx: None,
            saved_candidates: Vec::new(),
            saved_duration: 0.0,
            manual: candidates::ManualUi::default(),
            chat_models: ModelList::default(),
            transcription_models: ModelList::default(),
            webcam: webcam::WebcamUi::default(),
            layout_editor: layout_editor::LayoutEditor::default(),
            cache_meta: None,
            ignore_cache: false,
            quick: quick_export::QuickState::default(),
        };
        app.check_ffmpeg();
        // Restos de vistas previas de ejecuciones anteriores (best effort, en un hilo).
        std::thread::spawn(media::preview::cleanup_stale);
        app
    }

    /// Vuelve a leer la caché del video elegido (al elegirlo o al terminar un análisis).
    fn refresh_cache_info(&mut self) {
        self.cache_meta = self
            .input
            .as_deref()
            .and_then(crate::cache::lookup)
            .map(|e| CacheMeta {
                saved_at: e.saved_at,
                detection_fp: e.detection_fp,
                ai_fp: e.ai_fp,
            });
    }

    /// Fecha del análisis guardado si se reutilizaría (los candidatos valen con la config actual).
    fn reusable_cache_date(&self) -> Option<String> {
        let m = self.cache_meta.as_ref()?;
        (m.detection_fp == crate::cache::detection_fingerprint(&self.config))
            .then(|| crate::cache::format_date(m.saved_at))
    }

    /// Si la IA también se reutiliza (misma huella de IA).
    fn cache_has_same_ai(&self) -> bool {
        self.cache_meta
            .as_ref()
            .is_some_and(|m| m.ai_fp == crate::cache::ai_fingerprint(&self.config))
    }

    fn is_running(&self) -> bool {
        self.job.is_some()
    }

    fn push_log(&mut self, line: impl Into<String>) {
        if self.log.len() >= MAX_LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line.into());
    }

    /// Lanza la comprobación de ffmpeg en un hilo.
    fn check_ffmpeg(&mut self) {
        let (tx, rx) = mpsc::channel();
        let dir = self.config.ffmpeg_dir.clone();
        self.ffmpeg_status = FfmpegStatus::Checking;
        self.ffmpeg_paths = None;
        self.ffmpeg_rx = Some(rx);
        std::thread::spawn(move || {
            let res = media::ffmpeg::resolve(dir.as_deref()).map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
    }

    /// Lanza "Probar conexión" en un hilo.
    fn test_connection(&mut self) {
        let (tx, rx) = mpsc::channel();
        let cfg = self.config.clone();
        self.conn_test = Some(ConnTest::Running);
        self.conn_rx = Some(rx);
        std::thread::spawn(move || {
            let res = ai::test_connection(&cfg).map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
    }

    /// Carga la lista de modelos de chat o de transcripción en un hilo.
    fn load_models(&mut self, transcription: bool) {
        let (tx, rx) = mpsc::channel();
        let cfg = self.config.clone();
        let list = if transcription {
            &mut self.transcription_models
        } else {
            &mut self.chat_models
        };
        list.error = None;
        list.rx = Some(rx);
        std::thread::spawn(move || {
            let res = if transcription {
                ai::list_transcription_models(&cfg)
            } else {
                ai::list_models(&cfg)
            };
            let _ = tx.send(res.map_err(|e| e.to_string()));
        });
    }

    /// Hay candidatos guardados para repetir solo la consulta a la IA.
    fn can_retry_ai(&self) -> bool {
        !self.saved_candidates.is_empty() && self.input.is_some() && !self.is_running()
    }

    /// Repite solo `select_clips` con los candidatos guardados y la config actual.
    fn retry_ai(&mut self) {
        if !self.can_retry_ai() {
            return;
        }
        self.review.clear();
        self.reset_quick_export();
        self.error = None;
        self.fraction = 0.0;
        self.message = String::new();
        self.stage = Stage::QueryingAi;
        self.started_at = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = pipeline::spawn_ai_retry(
            self.saved_duration,
            self.config.clone(),
            self.saved_candidates.clone(),
            self.input.clone(),
            tx,
            Arc::clone(&cancel),
        );
        self.job = Some(Job { rx, cancel, handle });
        self.push_log("Reintentando con la IA…");
    }

    /// Guarda la config en disco; si falla, deja un aviso.
    fn persist_config_quiet(&mut self) {
        if let Err(e) = config::save(&self.config) {
            self.notice = Some(format!("No se pudo guardar la configuración: {e}"));
        }
    }

    /// Motivo por el que no se puede generar, si lo hay.
    fn start_blocker(&self) -> Option<String> {
        match &self.ffmpeg_status {
            FfmpegStatus::Checking => return Some("Comprobando ffmpeg…".to_string()),
            FfmpegStatus::Missing(_) => {
                return Some("ffmpeg no está disponible (revisa la barra superior).".to_string());
            }
            FfmpegStatus::Ok => {}
        }
        if self.input.is_none() {
            return Some("Elige un video de entrada.".to_string());
        }
        if self.output_dir.is_none() {
            return Some("Elige una carpeta de salida.".to_string());
        }
        config::validate(&self.config).err()
    }

    fn start_job(&mut self) {
        let (Some(input), Some(_)) = (self.input.clone(), self.output_dir.as_ref()) else {
            return;
        };
        self.clips.clear();
        self.review.clear();
        self.reset_quick_export();
        self.summary = None;
        self.preview_error = None;
        self.log.clear();
        self.error = None;
        self.candidates = 0;
        self.saved_candidates.clear();
        self.saved_duration = 0.0;
        self.video_duration = None;
        self.fraction = 0.0;
        self.message = String::new();
        self.stage = Stage::CheckingFfmpeg;
        self.started_at = Some(Instant::now());

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut config = self.config.clone();
        // Para poder obtener max_clips clips hacen falta al menos tantos candidatos.
        config.analysis.max_candidates = effective_max_candidates(&config);
        let req = AnalysisRequest {
            input,
            config,
            use_cache: !self.ignore_cache,
        };
        let handle = pipeline::spawn_analysis(req, tx, Arc::clone(&cancel));
        self.job = Some(Job { rx, cancel, handle });
        self.push_log("Trabajo iniciado.");
    }

    fn cancel_job(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Ordering::Relaxed);
            self.message = "Cancelando…".to_string();
        }
    }

    /// Procesa todos los mensajes pendientes sin bloquear.
    fn poll(&mut self) {
        if let Some(rx) = &self.ffmpeg_rx {
            match rx.try_recv() {
                Ok(Ok(paths)) => {
                    self.ffmpeg_paths = Some(paths);
                    self.ffmpeg_status = FfmpegStatus::Ok;
                    self.ffmpeg_rx = None;
                }
                Ok(Err(e)) => {
                    self.ffmpeg_status = FfmpegStatus::Missing(e);
                    self.ffmpeg_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.ffmpeg_status =
                        FfmpegStatus::Missing("La comprobación de ffmpeg falló.".to_string());
                    self.ffmpeg_rx = None;
                }
            }
        }
        if let Some(rx) = &self.conn_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.conn_test = Some(match res {
                        Ok(()) => ConnTest::Ok,
                        Err(e) => ConnTest::Failed(e),
                    });
                    self.conn_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.conn_test = Some(ConnTest::Failed("La prueba falló.".to_string()));
                    self.conn_rx = None;
                }
            }
        }

        if let Some(rx) = &self.preview_rx {
            let done = match rx.try_recv() {
                Ok(res) => {
                    if let Err(e) = res {
                        self.preview_error = Some(e);
                    }
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Disconnected) => {
                    self.preview_error = Some("La vista previa falló.".to_string());
                    true
                }
            };
            if done {
                self.preview_rx = None;
                self.preview_busy = None;
            }
        }

        self.poll_quick_export();
        self.chat_models.poll();
        self.transcription_models.poll();

        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(job) = &self.job {
            loop {
                match job.rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let mut finished = false;
        for ev in events {
            finished |= self.apply_event(ev);
        }
        if finished || disconnected {
            if disconnected && !finished {
                self.stage = Stage::Failed;
                self.error = Some("El trabajo terminó de forma inesperada.".to_string());
            }
            // El hilo ya terminó (o está terminando); soltamos el handle sin bloquear.
            self.job = None;
            self.refresh_cache_info();
        }
    }

    /// Aplica un evento. Devuelve true si es terminal.
    fn apply_event(&mut self, ev: ProgressEvent) -> bool {
        match ev {
            ProgressEvent::StageChanged(s) => {
                self.stage = s;
                if matches!(
                    s,
                    Stage::Analyzing
                        | Stage::DetectingEvents
                        | Stage::Transcribing
                        | Stage::QueryingAi
                        | Stage::Exporting
                        | Stage::BuildingSummary
                ) {
                    self.fraction = 0.0;
                }
                if s == Stage::Done {
                    self.fraction = 1.0;
                }
                self.push_log(format!("Etapa: {}", s.label()));
                // El análisis cierra el canal tras esta etapa: es un final normal.
                s == Stage::AwaitingSelection
            }
            ProgressEvent::Progress {
                fraction, message, ..
            } => {
                self.fraction = fraction.clamp(0.0, 1.0);
                self.message = message;
                false
            }
            ProgressEvent::VideoDuration(d) => {
                self.video_duration = Some(d);
                self.saved_duration = d;
                self.push_log(format!("Duración del video: {}", format_time(d)));
                false
            }
            ProgressEvent::CandidatesFound(c) => {
                self.candidates = c.len();
                self.saved_candidates = c;
                false
            }
            ProgressEvent::SuggestionsReceived(s) => {
                self.push_log(format!("La IA sugirió {} clips.", s.len()));
                self.reset_quick_export();
                self.review = s
                    .into_iter()
                    .map(|mut suggestion| {
                        suggestion.title =
                            suggestion.title.chars().take(review::MAX_TITLE).collect();
                        ReviewClip {
                            suggestion,
                            selected: true,
                            layout: None,
                        }
                    })
                    .collect();
                false
            }
            ProgressEvent::ClipExported(c) => {
                self.push_log(format!("Clip exportado: {}", c.path.display()));
                self.clips.push(c);
                false
            }
            ProgressEvent::SummaryExported(p) => {
                self.push_log(format!("Video resumen: {}", p.display()));
                self.summary = Some(p);
                false
            }
            ProgressEvent::Log(l) => {
                self.push_log(l);
                false
            }
            ProgressEvent::Finished => {
                self.stage = Stage::Done;
                self.fraction = 1.0;
                let secs = self.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                self.message = format!("Listo en {secs} s.");
                true
            }
            ProgressEvent::Failed(msg) => {
                self.stage = Stage::Failed;
                self.push_log(format!("Error: {msg}"));
                self.error = Some(msg);
                true
            }
            ProgressEvent::Cancelled => {
                self.stage = Stage::Cancelled;
                self.message = "Operación cancelada.".to_string();
                self.push_log("Operación cancelada.");
                true
            }
        }
    }
}

impl eframe::App for StreamClipperApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();

        self.top_bar(ui);
        self.settings_panel(ui);
        self.central_panel(ui);
        self.webcam_window(ui.ctx());
        self.layout_editor_window(ui.ctx());

        // Solo repintamos periódicamente mientras haya trabajo pendiente.
        if self.is_running()
            || self.ffmpeg_rx.is_some()
            || self.conn_rx.is_some()
            || self.preview_rx.is_some()
            || self.quick_export_busy()
            || self.webcam.loading()
            || self.layout_editor_busy()
            || self.chat_models.loading()
            || self.transcription_models.loading()
        {
            ui.ctx().request_repaint_after(REPAINT_INTERVAL);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        media::preview::cleanup_own();
        self.quick.shutdown();
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            // Espera breve para que el hilo mate los ffmpeg hijos.
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !job.handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

impl StreamClipperApp {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Stream Clipper");
                ui.separator();
                match &self.ffmpeg_status {
                    FfmpegStatus::Checking => {
                        ui.spinner();
                        ui.label("Comprobando ffmpeg…");
                    }
                    FfmpegStatus::Ok => {
                        ui.colored_label(
                            egui::Color32::from_rgb(80, 200, 120),
                            "✔ ffmpeg encontrado",
                        );
                    }
                    FfmpegStatus::Missing(e) => {
                        ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
                    }
                }
                let checking = self.ffmpeg_status == FfmpegStatus::Checking;
                if ui
                    .add_enabled(!checking, egui::Button::new("Re-detectar"))
                    .clicked()
                {
                    self.check_ffmpeg();
                }
            });
        });
    }
}

/// Candidatos a conservar al analizar: nunca menos que `max_clips`.
fn effective_max_candidates(cfg: &AppConfig) -> usize {
    cfg.analysis.max_candidates.max(cfg.max_clips as usize)
}

/// Abre un proceso del explorador sin esperar; devuelve un error legible si falla.
fn spawn_explorer(args: &[String]) -> Result<(), String> {
    Command::new("explorer")
        .args(args)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("No se pudo abrir el explorador: {e}"))
}

/// Formatea segundos como `mm:ss` o `h:mm:ss`.
fn format_time(sec: f64) -> String {
    let total = if sec.is_finite() && sec > 0.0 {
        sec.round() as u64
    } else {
        0
    };
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_max_candidates, format_time};
    use crate::models::AppConfig;

    #[test]
    fn candidates_cover_max_clips() {
        let mut c = AppConfig::default();
        c.analysis.max_candidates = 10;
        c.max_clips = 40;
        assert_eq!(effective_max_candidates(&c), 40);
        c.analysis.max_candidates = 60;
        assert_eq!(effective_max_candidates(&c), 60);
    }

    #[test]
    fn formats_minutes() {
        assert_eq!(format_time(0.0), "00:00");
        assert_eq!(format_time(5.0), "00:05");
        assert_eq!(format_time(65.0), "01:05");
        assert_eq!(format_time(599.4), "09:59");
    }

    #[test]
    fn formats_hours() {
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(3725.0), "1:02:05");
        assert_eq!(format_time(36000.0), "10:00:00");
    }

    #[test]
    fn handles_invalid() {
        assert_eq!(format_time(-3.0), "00:00");
        assert_eq!(format_time(f64::NAN), "00:00");
        assert_eq!(format_time(f64::INFINITY), "00:00");
    }
}
