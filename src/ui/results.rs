//! Tabla de clips exportados.

use eframe::egui;

use super::{StreamClipperApp, format_time, spawn_explorer};

impl StreamClipperApp {
    pub(super) fn results_section(&mut self, ui: &mut egui::Ui) {
        if self.clips.is_empty() {
            return;
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.heading(format!("Clips ({})", self.clips.len()));
            if let Some(dir) = self.output_dir.clone()
                && ui.button("Abrir carpeta de salida").clicked()
            {
                self.report_open(spawn_explorer(&[dir.display().to_string()]));
            }
        });

        let mut action: Option<Result<(), String>> = None;
        egui::ScrollArea::horizontal()
            .id_salt("results_scroll")
            .show(ui, |ui| {
                egui::Grid::new("results_grid")
                    .striped(true)
                    .num_columns(6)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        for h in ["#", "Título", "Inicio–Fin", "Duración", "Motivo", ""] {
                            ui.strong(h);
                        }
                        ui.end_row();
                        for c in &self.clips {
                            let s = &c.suggestion;
                            ui.label(c.index.to_string());
                            ui.label(&s.title);
                            ui.label(format!(
                                "{}–{}",
                                format_time(s.start_sec),
                                format_time(s.end_sec)
                            ));
                            ui.label(format_time(c.duration_sec));
                            ui.add_sized([260.0, 0.0], egui::Label::new(&s.reason).wrap());
                            ui.horizontal(|ui| {
                                if ui.button("Abrir").clicked() {
                                    action = Some(spawn_explorer(&[c.path.display().to_string()]));
                                }
                                if ui.button("Ver en carpeta").clicked() {
                                    action = Some(spawn_explorer(&[format!(
                                        "/select,{}",
                                        c.path.display()
                                    )]));
                                }
                            });
                            ui.end_row();
                        }
                    });
            });
        if let Some(res) = action {
            self.report_open(res);
        }
    }

    fn report_open(&mut self, res: Result<(), String>) {
        if let Err(e) = res {
            self.notice = Some(e);
        }
    }
}
