//! Panel central: selección de archivos, progreso, errores y registro.

use eframe::egui;

use super::{FfmpegStatus, StreamClipperApp};
use crate::models::Stage;

const VIDEO_EXTS: [&str; 7] = ["mp4", "mkv", "mov", "flv", "ts", "webm", "avi"];

impl StreamClipperApp {
    pub(super) fn central_panel(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    self.files_section(ui);
                    ui.add_space(8.0);
                    self.run_section(ui);
                    self.error_box(ui);
                    self.tools_section(ui);
                    self.review_section(ui);
                    self.results_section(ui);
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new("Registro").show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("log_scroll")
                            .max_height(180.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &self.log {
                                    ui.label(egui::RichText::new(line).small().monospace());
                                }
                            });
                    });
                });
        });
    }

    fn files_section(&mut self, ui: &mut egui::Ui) {
        if let Some(n) = self.notice.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(egui::Color32::from_rgb(230, 170, 60), format!("⚠ {n}"));
                if ui.small_button("Cerrar").clicked() {
                    self.notice = None;
                }
            });
            ui.add_space(4.0);
        }

        let running = self.is_running();
        ui.add_enabled_ui(!running, |ui| {
            ui.heading("Video de entrada");
            ui.horizontal(|ui| {
                if ui.button("Elegir…").clicked() {
                    let mut dlg = rfd::FileDialog::new().add_filter("Video", &VIDEO_EXTS);
                    if let Some(dir) = &self.config.last_input_dir {
                        dlg = dlg.set_directory(dir);
                    }
                    if let Some(path) = dlg.pick_file() {
                        self.config.last_input_dir = path.parent().map(|p| p.to_path_buf());
                        self.input = Some(path);
                        self.discard_review();
                        self.saved_candidates.clear();
                        self.saved_duration = 0.0;
                        self.manual.show_candidates = false;
                        self.ignore_cache = false;
                        self.refresh_cache_info();
                        self.persist_config_quiet();
                    }
                }
                match &self.input {
                    Some(p) => ui.label(p.display().to_string()),
                    None => ui.weak("Ningún video seleccionado"),
                };
            });
            if let Some(date) = self.reusable_cache_date() {
                ui.horizontal_wrapped(|ui| {
                    let what = if self.cache_has_same_ai() {
                        "Se reutilizará el resultado."
                    } else {
                        "Se reutilizarán los momentos detectados y solo se consultará de nuevo a la IA."
                    };
                    ui.weak(format!("Este video ya fue analizado ({date}). {what}"));
                    ui.checkbox(
                        &mut self.ignore_cache,
                        "Analizar de nuevo (ignorar lo guardado)",
                    );
                });
            }

            ui.add_space(6.0);
            ui.heading("Carpeta de salida");
            ui.horizontal(|ui| {
                if ui.button("Elegir…").clicked() {
                    let mut dlg = rfd::FileDialog::new();
                    if let Some(dir) = &self.output_dir {
                        dlg = dlg.set_directory(dir);
                    }
                    if let Some(dir) = dlg.pick_folder() {
                        self.config.last_output_dir = Some(dir.clone());
                        self.output_dir = Some(dir);
                        self.persist_config_quiet();
                    }
                }
                match &self.output_dir {
                    Some(p) => ui.label(p.display().to_string()),
                    None => ui.weak("Ninguna carpeta seleccionada"),
                };
            });
        });
    }

    fn run_section(&mut self, ui: &mut egui::Ui) {
        if self.is_running() {
            ui.horizontal(|ui| {
                if ui
                    .add_sized([140.0, 34.0], egui::Button::new("Cancelar"))
                    .clicked()
                {
                    self.cancel_job();
                }
                let mut text = self.stage.label().to_string();
                if !self.message.is_empty() {
                    text.push_str(" — ");
                    text.push_str(&self.message);
                }
                ui.add(
                    egui::ProgressBar::new(self.fraction)
                        .text(text)
                        .desired_width(ui.available_width())
                        .animate(true),
                );
            });
            if let Some(d) = self.video_duration {
                ui.weak(format!(
                    "Duración del video: {} · Candidatos: {}",
                    super::format_time(d),
                    self.candidates
                ));
            }
        } else {
            let blocker = self.start_blocker();
            let analyze_label = if self.review.is_empty() {
                "Analizar video"
            } else {
                "Volver a analizar"
            };
            let btn = egui::Button::new(egui::RichText::new(analyze_label).size(18.0));
            if ui
                .add_enabled(blocker.is_none(), btn.min_size(egui::vec2(200.0, 40.0)))
                .clicked()
            {
                self.start_job();
            }
            if let Some(why) = blocker
                && !matches!(self.ffmpeg_status, FfmpegStatus::Checking)
            {
                ui.weak(why);
            }
            match self.stage {
                Stage::Done => {
                    let mut text = format!("✔ Completado. {} clips exportados", self.clips.len());
                    if self.summary.is_some() {
                        text.push_str(" y video resumen");
                    }
                    text.push('.');
                    ui.colored_label(egui::Color32::from_rgb(80, 200, 120), text);
                }
                Stage::AwaitingSelection => {
                    ui.label("Elige y revisa los clips abajo, luego exporta.");
                }
                Stage::Cancelled => {
                    ui.label("Operación cancelada.");
                }
                _ => {}
            }
        }
    }

    fn error_box(&mut self, ui: &mut egui::Ui) {
        let Some(err) = self.error.clone() else {
            return;
        };
        ui.add_space(8.0);
        // Solo si falló la etapa de IA (no hay propuestas en revisión).
        let can_retry = self.can_retry_ai() && self.review.is_empty();
        let mut retry = false;
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(70, 20, 20))
            .stroke(egui::Stroke::new(1.5, egui::Color32::from_rgb(230, 80, 80)))
            .corner_radius(6.0)
            .inner_margin(10.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new("✖ Ocurrió un error")
                        .strong()
                        .color(egui::Color32::from_rgb(255, 140, 140)),
                );
                ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(255, 200, 200)));
                if can_retry {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(
                            "El análisis de audio se conserva: puedes cambiar el modelo en Configuración y reintentar solo la IA.",
                        )
                        .small(),
                    );
                    if ui.button("Reintentar con la IA").clicked() {
                        retry = true;
                    }
                }
            });
        if retry {
            self.retry_ai();
        }
    }
}
