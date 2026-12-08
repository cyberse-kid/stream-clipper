//! Panel lateral de configuración.

use eframe::egui;

use super::{ConnTest, StreamClipperApp};
use crate::config;
use crate::models::{AiProvider, PreviewPlayer};

const OK_COLOR: egui::Color32 = egui::Color32::from_rgb(80, 200, 120);
const ERR_COLOR: egui::Color32 = egui::Color32::from_rgb(230, 80, 80);

impl StreamClipperApp {
    pub(super) fn settings_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("settings")
            .resizable(true)
            .default_size(330.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.heading("Configuración");
                    ui.separator();
                    // La configuración no se edita mientras corre un trabajo.
                    let running = self.is_running();
                    ui.add_enabled_ui(!running, |ui| self.settings_contents(ui));
                });
            });
    }

    /// Botón "Cargar modelos" + desplegable. Devuelve true si hay que lanzar la carga.
    fn model_picker(&mut self, ui: &mut egui::Ui, transcription: bool) -> bool {
        let (list, target, id) = if transcription {
            (
                &self.transcription_models,
                &mut self.config.transcription_model,
                "transcription_model_pick",
            )
        } else {
            (&self.chat_models, &mut self.config.model, "model_pick")
        };
        let mut load = false;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!list.loading(), egui::Button::new("Cargar modelos"))
                .clicked()
            {
                load = true;
            }
            if list.loading() {
                ui.spinner();
            }
            if !list.items.is_empty() {
                egui::ComboBox::from_id_salt(id)
                    .selected_text("Elegir…")
                    .width(160.0)
                    .show_ui(ui, |ui| {
                        for item in &list.items {
                            ui.selectable_value(target, item.clone(), item);
                        }
                    });
            }
        });
        if let Some(e) = &list.error {
            ui.colored_label(ERR_COLOR, format!("✖ {e}"));
        }
        load
    }

    fn settings_contents(&mut self, ui: &mut egui::Ui) {
        ui.label("Proveedor de IA");
        let before = self.config.provider;
        egui::ComboBox::from_id_salt("provider")
            .selected_text(self.config.provider.label())
            .show_ui(ui, |ui| {
                for p in [AiProvider::Groq, AiProvider::OpenAi, AiProvider::Custom] {
                    ui.selectable_value(&mut self.config.provider, p, p.label());
                }
            });
        if self.config.provider != before && self.config.provider != AiProvider::Custom {
            self.config.base_url = self.config.provider.default_base_url().to_string();
            self.config.model = self.config.provider.default_model().to_string();
            self.config.transcription_model = self
                .config
                .provider
                .default_transcription_model()
                .to_string();
        }

        ui.add_space(4.0);
        ui.label("URL base");
        ui.add(egui::TextEdit::singleline(&mut self.config.base_url).desired_width(f32::INFINITY));
        ui.label("Modelo");
        ui.add(egui::TextEdit::singleline(&mut self.config.model).desired_width(f32::INFINITY));
        if self.model_picker(ui, false) {
            self.load_models(false);
        }

        ui.label("API key");
        ui.add(
            egui::TextEdit::singleline(&mut self.config.api_key)
                .password(!self.show_key)
                .desired_width(f32::INFINITY),
        );
        ui.checkbox(&mut self.show_key, "Mostrar");
        ui.label(
            egui::RichText::new(
                "La API key se guarda localmente en tu equipo y solo se envía a tu proveedor.",
            )
            .small()
            .weak(),
        );

        ui.horizontal(|ui| {
            let testing = self.conn_test == Some(ConnTest::Running);
            if ui
                .add_enabled(!testing, egui::Button::new("Probar conexión"))
                .clicked()
            {
                self.test_connection();
            }
            match &self.conn_test {
                Some(ConnTest::Running) => {
                    ui.spinner();
                }
                Some(ConnTest::Ok) => {
                    ui.colored_label(OK_COLOR, "✔ Conexión correcta");
                }
                Some(ConnTest::Failed(e)) => {
                    ui.colored_label(ERR_COLOR, format!("✖ {e}"));
                }
                None => {}
            }
        });

        ui.separator();
        ui.label("Carpeta de ffmpeg (opcional)");
        let mut dir_text = self
            .config
            .ffmpeg_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        ui.add_enabled(
            false,
            egui::TextEdit::singleline(&mut dir_text)
                .hint_text("Automático (PATH)")
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            if ui.button("Elegir…").clicked()
                && let Some(dir) = rfd::FileDialog::new().pick_folder()
            {
                self.config.ffmpeg_dir = Some(dir);
                self.check_ffmpeg();
            }
            if ui
                .add_enabled(
                    self.config.ffmpeg_dir.is_some(),
                    egui::Button::new("Quitar"),
                )
                .clicked()
            {
                self.config.ffmpeg_dir = None;
                self.check_ffmpeg();
            }
        });

        ui.separator();
        if self.config.output_format.is_vertical() {
            ui.add_enabled(
                false,
                egui::Checkbox::new(&mut true, "Recodificar clips (obligatorio en vertical)"),
            );
        } else {
            ui.checkbox(
                &mut self.config.reencode_clips,
                "Recodificar clips (más lento, corte exacto)",
            );
        }
        ui.checkbox(
            &mut self.config.use_gpu_encoder,
            "Usar GPU para codificar (más rápido)",
        );
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Webcam (formatos verticales con webcam)").strong());
        self.webcam_controls(ui);
        ui.add_space(4.0);
        ui.add(
            egui::Slider::new(
                &mut self.config.max_clips,
                1..=crate::models::MAX_CLIPS_LIMIT,
            )
            .text("Máx. clips"),
        );
        ui.horizontal(|ui| {
            ui.label("Reproductor de vista previa");
            egui::ComboBox::from_id_salt("preview_player")
                .selected_text(self.config.preview_player.label())
                .show_ui(ui, |ui| {
                    for p in [PreviewPlayer::Windows, PreviewPlayer::Ffplay] {
                        ui.selectable_value(&mut self.config.preview_player, p, p.label());
                    }
                });
        });

        ui.separator();
        ui.checkbox(
            &mut self.config.detect_lol_events,
            "Detectar kills y muertes (League of Legends)",
        );
        ui.label(
            egui::RichText::new(
                "Lee el K/D/A del HUD con el OCR de Windows (local, sin red). La zona se localiza sola;                  si no es LoL se ignora.",
            )
            .small()
            .weak(),
        );

        ui.separator();
        ui.label(egui::RichText::new("Transcripción de voz").strong());
        ui.checkbox(
            &mut self.config.transcribe,
            "Transcribir voz (detecta jugadas y mejora títulos)",
        );
        ui.add_enabled_ui(self.config.transcribe, |ui| {
            ui.label("Modelo de transcripción");
            ui.add(
                egui::TextEdit::singleline(&mut self.config.transcription_model)
                    .desired_width(f32::INFINITY),
            );
            if self.model_picker(ui, true) {
                self.load_models(true);
            }
            ui.horizontal(|ui| {
                ui.label("Idioma");
                ui.add(
                    egui::TextEdit::singleline(&mut self.config.transcription_language)
                        .hint_text("es")
                        .desired_width(60.0),
                );
                ui.label(egui::RichText::new("(vacío = automático)").small().weak());
            });
            ui.add(
                egui::Slider::new(&mut self.config.transcribe_max, 1..=30)
                    .text("Máx. tramos a transcribir"),
            );
            ui.label("Palabras clave");
            ui.add(
                egui::TextEdit::multiline(&mut self.config.transcription_keywords)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
        });
        ui.label(
            egui::RichText::new(
                "Se envía a tu proveedor solo el audio de los tramos candidatos, nunca el video.",
            )
            .small()
            .weak(),
        );

        egui::CollapsingHeader::new("Avanzado").show(ui, |ui| {
            let a = &mut self.config.analysis;
            ui.add(egui::Slider::new(&mut a.threshold_db, 2.0..=20.0).text("Umbral (dB)"));
            ui.horizontal(|ui| {
                ui.label("Duración mín. (s)");
                ui.add(egui::DragValue::new(&mut a.min_clip_sec).range(5.0..=600.0));
            });
            ui.horizontal(|ui| {
                ui.label("Duración máx. (s)");
                ui.add(egui::DragValue::new(&mut a.max_clip_sec).range(10.0..=900.0));
            });
            ui.horizontal(|ui| {
                ui.label("Máx. candidatos");
                ui.add(egui::DragValue::new(&mut a.max_candidates).range(1..=200));
            });
        });

        ui.separator();
        if ui.button("Guardar configuración").clicked() {
            self.save_result = Some(
                config::validate(&self.config)
                    .and_then(|()| config::save(&self.config).map_err(|e| e.to_string()))
                    .map(|()| "Configuración guardada.".to_string()),
            );
        }
        if ui
            .button("Borrar análisis guardados")
            .on_hover_text("Elimina el resultado guardado de los videos ya analizados.")
            .clicked()
        {
            let n = crate::cache::clear_all();
            self.refresh_cache_info();
            self.save_result = Some(Ok(format!("Análisis guardados borrados ({n}).")));
        }
        match &self.save_result {
            Some(Ok(m)) => {
                ui.colored_label(OK_COLOR, format!("✔ {m}"));
            }
            Some(Err(e)) => {
                ui.colored_label(ERR_COLOR, format!("✖ {e}"));
            }
            None => {}
        }
    }
}
