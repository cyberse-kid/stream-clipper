//! "Configurar webcam": muestra un fotograma del video y permite arrastrar un
//! rectángulo sobre la zona de la webcam.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use eframe::egui;

use super::StreamClipperApp;
use crate::media::FfmpegPaths;
use crate::media::frame::{FRAME_H, FRAME_W, extract_frame_rgba};
use crate::models::NormRect;

/// Fotograma RGBA y aspecto (ancho/alto) de la fuente si se pudo medir.
type FrameResult = Result<(Vec<u8>, Option<f32>), String>;

/// Posición por defecto del fotograma (1/3 de la duración).
const DEFAULT_POS_PCT: f32 = 100.0 / 3.0;

pub(super) struct WebcamUi {
    open: bool,
    rx: Option<Receiver<FrameResult>>,
    texture: Option<egui::TextureHandle>,
    error: Option<String>,
    /// Posición del fotograma en % de la duración.
    pos_pct: f32,
    /// Rectángulo en edición (normalizado).
    rect: Option<NormRect>,
    /// Aspecto (ancho/alto) de la fuente, para normalizar el diseño vertical.
    src_aspect: Option<f32>,
    /// Esquina donde empezó el arrastre (normalizada).
    anchor: Option<egui::Pos2>,
}

impl Default for WebcamUi {
    fn default() -> Self {
        Self {
            open: false,
            rx: None,
            texture: None,
            error: None,
            pos_pct: DEFAULT_POS_PCT,
            rect: None,
            src_aspect: None,
            anchor: None,
        }
    }
}

impl WebcamUi {
    pub(super) fn loading(&self) -> bool {
        self.rx.is_some()
    }
}

/// Lanza en un hilo la extracción de un fotograma al `pct` % de la duración.
fn spawn_frame(paths: FfmpegPaths, input: PathBuf, pct: f32) -> Receiver<FrameResult> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let aspect = crate::media::ffmpeg::probe_video_size(&paths, &input)
            .ok()
            .filter(|&(w, h)| w > 0 && h > 0)
            .map(|(w, h)| w as f32 / h as f32);
        let res = crate::media::ffmpeg::probe_duration(&paths, &input)
            .map_err(|e| e.to_string())
            .and_then(|d| {
                let t = if d.is_finite() {
                    d * f64::from(pct) / 100.0
                } else {
                    0.0
                };
                extract_frame_rgba(&paths, &input, t).map_err(|e| e.to_string())
            })
            .map(|rgba| (rgba, aspect));
        let _ = tx.send(res);
    });
    rx
}

enum Action {
    None,
    Save,
    Clear,
    Cancel,
    Reload,
}

impl StreamClipperApp {
    /// Botón "Configurar webcam…", estado actual y casilla de ocultar la webcam.
    pub(super) fn webcam_controls(&mut self, ui: &mut egui::Ui) {
        let can_open = self.input.is_some() && self.ffmpeg_paths.is_some();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(can_open, egui::Button::new("Configurar webcam…"))
                .on_disabled_hover_text("Elige primero un video de entrada.")
                .clicked()
            {
                self.open_webcam_editor();
            }
            match self.config.webcam_rect {
                Some(_) => ui.weak("Webcam marcada"),
                None => ui.weak("Sin webcam marcada"),
            };
        });
        if self.config.webcam_rect.is_none()
            && matches!(
                self.config.output_format,
                crate::models::OutputFormat::VerticalWebcam
                    | crate::models::OutputFormat::VerticalWebcamFull
            )
        {
            ui.colored_label(
                egui::Color32::from_rgb(230, 170, 60),
                "⚠ Falta marcar la webcam: sin ella se exporta sin webcam \
                 (recorte central o fondo desenfocado).",
            );
        }
        ui.checkbox(
            &mut self.config.hide_webcam_in_gameplay,
            "Ocultar la webcam dentro del juego",
        );
    }

    fn open_webcam_editor(&mut self) {
        let (Some(paths), Some(input)) = (self.ffmpeg_paths.clone(), self.input.clone()) else {
            return;
        };
        let w = &mut self.webcam;
        w.open = true;
        w.error = None;
        w.texture = None;
        w.anchor = None;
        w.rect = self.config.webcam_rect;
        w.pos_pct = DEFAULT_POS_PCT;
        w.rx = Some(spawn_frame(paths, input, w.pos_pct));
    }

    /// Ventana modal-ish de marcado de la webcam (no hace nada si está cerrada).
    pub(super) fn webcam_window(&mut self, ctx: &egui::Context) {
        if !self.webcam.open {
            return;
        }
        // Resultado del hilo de extracción.
        if let Some(rx) = &self.webcam.rx {
            match rx.try_recv() {
                Ok(Ok((rgba, aspect))) => {
                    if aspect.is_some() {
                        self.webcam.src_aspect = aspect;
                    }
                    let img = egui::ColorImage::from_rgba_unmultiplied([FRAME_W, FRAME_H], &rgba);
                    self.webcam.texture =
                        Some(ctx.load_texture("webcam_frame", img, egui::TextureOptions::LINEAR));
                    self.webcam.error = None;
                    self.webcam.rx = None;
                }
                Ok(Err(e)) => {
                    self.webcam.error = Some(e);
                    self.webcam.rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.webcam.error = Some("Falló la extracción del fotograma.".into());
                    self.webcam.rx = None;
                }
            }
        }

        let mut w = std::mem::take(&mut self.webcam);
        let mut open = true;
        let mut action = Action::None;
        egui::Window::new("Configurar webcam")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                action = webcam_contents(ui, &mut w);
            });
        if !open {
            action = Action::Cancel;
        }
        match action {
            Action::None => {}
            Action::Cancel => w.open = false,
            Action::Clear => {
                self.config.webcam_rect = None;
                if let Some(l) = &mut self.config.portrait_layout {
                    l.cam = None;
                    *l = l.normalized(w.src_aspect.unwrap_or(16.0 / 9.0));
                }
                self.persist_config_quiet();
                w.rect = None;
                w.open = false;
            }
            Action::Save => match w.rect.and_then(NormRect::clamped) {
                Some(r) => {
                    self.config.webcam_rect = Some(r);
                    // Mantiene coherente el diseño vertical general.
                    if let Some(l) = &mut self.config.portrait_layout {
                        l.cam = Some(r);
                        *l = l.normalized(w.src_aspect.unwrap_or(16.0 / 9.0));
                    }
                    self.persist_config_quiet();
                    w.open = false;
                }
                None => {
                    w.error = Some("Arrastra sobre la imagen para marcar la webcam.".into());
                }
            },
            Action::Reload => {
                if let (Some(paths), Some(input)) = (self.ffmpeg_paths.clone(), self.input.clone())
                {
                    w.error = None;
                    w.rx = Some(spawn_frame(paths, input, w.pos_pct));
                }
            }
        }
        self.webcam = w;
    }
}

fn webcam_contents(ui: &mut egui::Ui, w: &mut WebcamUi) -> Action {
    let mut action = Action::None;
    ui.label("Arrastra sobre la imagen para marcar donde está tu webcam.");
    let size = egui::vec2(FRAME_W as f32, FRAME_H as f32);
    let (area, resp) = ui.allocate_exact_size(size, egui::Sense::drag());
    let painter = ui.painter_at(area);
    match &w.texture {
        Some(tex) => {
            painter.image(
                tex.id(),
                area,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        None => {
            painter.rect_filled(area, 0.0, egui::Color32::from_gray(30));
            if w.rx.is_some() {
                ui.put(
                    egui::Rect::from_center_size(area.center(), egui::vec2(24.0, 24.0)),
                    egui::Spinner::new(),
                );
            }
        }
    }
    let norm = |p: egui::Pos2| {
        egui::pos2(
            ((p.x - area.left()) / area.width()).clamp(0.0, 1.0),
            ((p.y - area.top()) / area.height()).clamp(0.0, 1.0),
        )
    };
    if w.texture.is_some() {
        if resp.drag_started()
            && let Some(p) = resp.interact_pointer_pos()
        {
            w.anchor = Some(norm(p));
        }
        if resp.dragged()
            && let (Some(a), Some(p)) = (w.anchor, resp.interact_pointer_pos())
        {
            let b = norm(p);
            w.rect = Some(NormRect::new(
                a.x.min(b.x),
                a.y.min(b.y),
                (a.x - b.x).abs(),
                (a.y - b.y).abs(),
            ));
        }
    }
    if let Some(r) = w.rect {
        let rr = egui::Rect::from_min_size(
            egui::pos2(
                area.left() + r.x * area.width(),
                area.top() + r.y * area.height(),
            ),
            egui::vec2(r.w * area.width(), r.h * area.height()),
        );
        painter.rect_filled(
            rr,
            0.0,
            egui::Color32::from_rgba_unmultiplied(255, 200, 0, 40),
        );
        painter.rect_stroke(
            rr,
            0.0,
            egui::Stroke::new(2.0, egui::Color32::from_rgb(255, 200, 0)),
            egui::StrokeKind::Inside,
        );
    }

    ui.horizontal(|ui| {
        ui.label("Posición del fotograma");
        ui.add(
            egui::Slider::new(&mut w.pos_pct, 0.0..=99.0)
                .suffix(" %")
                .fixed_decimals(0),
        );
        if ui
            .add_enabled(w.rx.is_none(), egui::Button::new("Otro fotograma"))
            .clicked()
        {
            action = Action::Reload;
        }
    });
    if let Some(e) = &w.error {
        ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
    }
    ui.horizontal(|ui| {
        if ui
            .add_enabled(w.rect.is_some(), egui::Button::new("Guardar"))
            .clicked()
        {
            action = Action::Save;
        }
        if ui.button("Borrar").clicked() {
            action = Action::Clear;
        }
        if ui.button("Cancelar").clicked() {
            action = Action::Cancel;
        }
    });
    action
}
