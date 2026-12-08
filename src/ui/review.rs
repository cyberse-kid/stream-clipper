//! Pantalla de revisión (elegir/editar clips) y panel de exportación.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Instant;

use eframe::egui;

use super::layout_editor::Target;
use super::quick_export::QuickResult;
use super::{Job, StreamClipperApp, format_time, spawn_explorer};
use crate::media::preview;
use crate::models::{ExportRequest, OutputFormat, Stage};
use crate::pipeline;

/// Máximo de caracteres del título editable.
pub(super) const MAX_TITLE: usize = 80;

const FORMATS: [OutputFormat; 5] = [
    OutputFormat::Original,
    OutputFormat::VerticalCrop,
    OutputFormat::VerticalBlur,
    OutputFormat::VerticalWebcam,
    OutputFormat::VerticalWebcamFull,
];

impl StreamClipperApp {
    /// Indica si hay que mostrar la revisión.
    fn review_visible(&self) -> bool {
        !self.review.is_empty()
    }

    pub(super) fn review_section(&mut self, ui: &mut egui::Ui) {
        if !self.review_visible() {
            return;
        }
        ui.add_space(8.0);
        // Mientras se exporta, la revisión queda deshabilitada.
        let busy = self.is_running();
        ui.add_enabled_ui(!busy, |ui| {
            self.review_list(ui);
            ui.add_space(8.0);
            self.export_panel(ui);
        });
    }

    fn review_list(&mut self, ui: &mut egui::Ui) {
        ui.heading("Revisión de clips");
        let total = self.review.len();
        let selected = self.review.iter().filter(|c| c.selected).count();
        ui.horizontal(|ui| {
            if ui.button("Seleccionar todos").clicked() {
                self.review.iter_mut().for_each(|c| c.selected = true);
            }
            if ui.button("Ninguno").clicked() {
                self.review.iter_mut().for_each(|c| c.selected = false);
            }
            ui.label(format!("{selected} de {total} seleccionados"));
        });
        ui.add_space(4.0);

        let player = self.config.preview_player;
        let can_preview = self
            .ffmpeg_paths
            .as_ref()
            .is_some_and(|p| preview::can_preview(p, player));
        let preview_busy = self.preview_busy;
        let mut preview_idx: Option<usize> = None;
        let mut design_idx: Option<usize> = None;
        let show_design = self.layout_editor_applies();
        let can_design = self.input.is_some() && self.ffmpeg_paths.is_some();
        let quick_running = self
            .quick
            .job
            .as_ref()
            .map(|j| (j.idx, j.started.elapsed()));
        let can_quick = can_design && self.output_dir.is_some() && quick_running.is_none();
        let mut quick_start: Option<usize> = None;
        let mut quick_cancel = false;
        let mut open_action: Option<Result<(), String>> = None;
        for (i, clip) in self.review.iter_mut().enumerate() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.checkbox(&mut clip.selected, "");
                    ui.strong(format!("#{}", i + 1));
                    ui.add(
                        egui::TextEdit::singleline(&mut clip.suggestion.title)
                            .char_limit(MAX_TITLE)
                            .desired_width(f32::INFINITY),
                    );
                });
                ui.horizontal(|ui| {
                    let s = &clip.suggestion;
                    ui.label(format!(
                        "{}–{}  ({})",
                        format_time(s.start_sec),
                        format_time(s.end_sec),
                        format_time(s.end_sec - s.start_sec)
                    ));
                    let enabled = can_preview && preview_busy.is_none();
                    let btn = ui.add_enabled(enabled, egui::Button::new("▶ Vista previa"));
                    let btn = if can_preview {
                        btn
                    } else {
                        btn.on_disabled_hover_text("Necesita ffplay (viene con ffmpeg)")
                    };
                    if btn.clicked() {
                        preview_idx = Some(i);
                    }
                    if preview_busy == Some(i) {
                        ui.spinner();
                        ui.label("Preparando vista previa…");
                    }
                    if show_design {
                        if ui
                            .add_enabled(can_design, egui::Button::new("Diseño"))
                            .on_hover_text("Editar el diseño vertical de este clip")
                            .clicked()
                        {
                            design_idx = Some(i);
                        }
                        if clip.layout.is_some() {
                            ui.colored_label(
                                egui::Color32::from_rgb(255, 120, 210),
                                "● diseño propio",
                            );
                            if ui.small_button("Usar diseño general").clicked() {
                                clip.layout = None;
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let btn = ui
                        .add_enabled(can_quick, egui::Button::new("📱 Exportar vertical"))
                        .on_hover_text(
                            "Exporta solo este clip en vertical ahora mismo (usa su diseño                              propio si lo tiene). No cambia la selección ni el video resumen.",
                        );
                    if btn.clicked() {
                        quick_start = Some(i);
                    }
                    match (quick_running, self.quick.results.get(&i)) {
                        (Some((idx, el)), _) if idx == i => {
                            ui.spinner();
                            ui.label(format!("Exportando… {} s", el.as_secs()));
                            if ui.small_button("Cancelar").clicked() {
                                quick_cancel = true;
                            }
                        }
                        (_, Some(QuickResult::Done(path))) => {
                            ui.colored_label(egui::Color32::from_rgb(80, 200, 120), "✓ Exportado");
                            if ui.small_button("Abrir").clicked() {
                                open_action = Some(spawn_explorer(&[path.display().to_string()]));
                            }
                            if ui.small_button("Carpeta").clicked() {
                                open_action = Some(spawn_explorer(&[format!(
                                    "/select,{}",
                                    path.display()
                                )]));
                            }
                        }
                        (_, Some(QuickResult::Failed(e))) => {
                            ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
                        }
                        _ => {}
                    }
                });
                ui.add(
                    egui::Label::new(egui::RichText::new(&clip.suggestion.reason).small()).wrap(),
                );
            });
        }

        if quick_cancel {
            self.cancel_quick_export();
        }
        if let Some(i) = quick_start {
            self.start_quick_export(i);
        }
        if let Some(Err(e)) = open_action {
            self.notice = Some(e);
        }

        if let Some(i) = design_idx {
            self.open_layout_editor(Target::Clip(i));
        }
        if let Some(i) = preview_idx {
            self.preview_error = None;
            if let (Some(paths), Some(input), Some(clip)) =
                (&self.ffmpeg_paths, &self.input, self.review.get(i))
            {
                // El recorte puede tardar: se hace en un hilo.
                let (tx, rx) = mpsc::channel();
                let paths = paths.clone();
                let input = input.clone();
                let s = clip.suggestion.clone();
                std::thread::spawn(move || {
                    let res = preview::open_preview(
                        &paths,
                        player,
                        &input,
                        s.start_sec,
                        s.end_sec,
                        &s.title,
                    )
                    .map_err(|e| format!("No se pudo abrir la vista previa: {e}"));
                    let _ = tx.send(res);
                });
                self.preview_rx = Some(rx);
                self.preview_busy = Some(i);
            }
        }
        if let Some(e) = &self.preview_error {
            ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
        }
    }

    fn export_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Exportar");
        ui.horizontal(|ui| {
            ui.label("Formato:");
            egui::ComboBox::from_id_salt("output_format")
                .selected_text(self.config.output_format.label())
                .show_ui(ui, |ui| {
                    for f in FORMATS {
                        ui.selectable_value(&mut self.config.output_format, f, f.label());
                    }
                });
        });
        ui.label(
            egui::RichText::new(
                "Vertical = para Shorts/TikTok/Reels; siempre recodifica, así que es más lento. \
                 El fondo desenfocado se recomienda para juegos.",
            )
            .small()
            .weak(),
        );
        if matches!(
            self.config.output_format,
            OutputFormat::VerticalWebcam | OutputFormat::VerticalWebcamFull
        ) {
            self.webcam_controls(ui);
        }
        if self.layout_editor_applies() {
            self.layout_editor_button(ui);
        }
        ui.checkbox(&mut self.config.export_individual, "Clips sueltos");
        ui.checkbox(&mut self.config.make_summary, "Video resumen para YouTube");
        if self.config.output_format.is_vertical() {
            ui.add_enabled(false, egui::Checkbox::new(&mut true, "Recodificar clips"));
        } else {
            ui.checkbox(
                &mut self.config.reencode_clips,
                "Recodificar clips (más lento, corte exacto)",
            );
        }

        let n = self.review.iter().filter(|c| c.selected).count();
        let blocker = if n == 0 {
            Some("Selecciona al menos un clip.")
        } else if !self.config.export_individual && !self.config.make_summary {
            Some("Marca al menos una opción: clips sueltos o video resumen.")
        } else if self.output_dir.is_none() {
            Some("Elige una carpeta de salida.")
        } else if self.quick_export_busy() {
            Some("Espera a que termine la exportación vertical rápida.")
        } else {
            None
        };
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let label = format!("Exportar {n} clips");
            let btn = egui::Button::new(egui::RichText::new(label).size(16.0));
            if ui
                .add_enabled(blocker.is_none(), btn.min_size(egui::vec2(180.0, 34.0)))
                .clicked()
            {
                self.start_export();
            }
            if ui.button("Descartar").clicked() {
                self.discard_review();
            }
        });
        if let Some(why) = blocker {
            ui.weak(why);
        }
    }

    /// Vuelve al estado inicial descartando la revisión.
    pub(super) fn discard_review(&mut self) {
        self.review.clear();
        self.reset_quick_export();
        self.clips.clear();
        self.summary = None;
        self.preview_error = None;
        self.error = None;
        self.message.clear();
        self.stage = Stage::Idle;
    }

    fn start_export(&mut self) {
        let (Some(input), Some(output_dir)) = (self.input.clone(), self.output_dir.clone()) else {
            return;
        };
        let clips: Vec<_> = self
            .review
            .iter()
            .filter(|c| c.selected)
            .enumerate()
            .map(|(i, c)| {
                let mut s = c.suggestion.clone();
                let title = s.title.trim();
                s.title = if title.is_empty() {
                    format!("Clip {}", i + 1)
                } else {
                    title.to_string()
                };
                s
            })
            .collect();
        if clips.is_empty() {
            return;
        }
        let layouts: Vec<_> = self
            .review
            .iter()
            .filter(|c| c.selected)
            .map(|c| c.layout)
            .collect();
        // Guarda automáticamente; un fallo solo avisa.
        self.persist_config_quiet();

        self.clips.clear();
        self.summary = None;
        self.error = None;
        self.fraction = 0.0;
        self.message = String::new();
        self.stage = Stage::Exporting;
        self.started_at = Some(Instant::now());

        let req = ExportRequest {
            input,
            output_dir,
            config: self.config.clone(),
            clips,
            layouts,
            number_offset: 0,
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = pipeline::spawn_export(req, tx, Arc::clone(&cancel));
        self.job = Some(Job { rx, cancel, handle });
        self.push_log("Exportación iniciada.");
    }
}
