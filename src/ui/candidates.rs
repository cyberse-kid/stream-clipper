//! Momentos detectados (candidatos) y alta manual de clips.

use eframe::egui;

use super::review::MAX_TITLE;
use super::{StreamClipperApp, format_time};
use crate::models::{CandidateSegment, ClipSuggestion, ReviewClip};

const DEFAULT_BEFORE: f64 = 20.0;
const DEFAULT_AFTER: f64 = 10.0;
/// Duración mínima de un clip manual.
const MIN_CLIP_SEC: f64 = 1.0;
/// Máximo de caracteres del transcript visible en la fila.
const TRANSCRIPT_PREVIEW: usize = 140;
/// Fracción de solape (sobre el más corto) a partir de la cual un momento se considera añadido.
const OVERLAP_ADDED: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum CandSort {
    #[default]
    Score,
    Time,
}

/// Estado de la UI de momentos detectados y del formulario manual.
pub(super) struct ManualUi {
    pub show_candidates: bool,
    sort: CandSort,
    /// Mostrar solo los momentos con kill o muerte detectadas.
    only_events: bool,
    time: String,
    before: f64,
    after: f64,
    title: String,
    error: Option<String>,
}

impl Default for ManualUi {
    fn default() -> Self {
        Self {
            show_candidates: false,
            sort: CandSort::default(),
            only_events: false,
            time: String::new(),
            before: DEFAULT_BEFORE,
            after: DEFAULT_AFTER,
            title: String::new(),
            error: None,
        }
    }
}

/// Interpreta un instante escrito por el usuario y lo devuelve en segundos.
///
/// Formatos: `h:mm:ss`, `mm:ss` o segundos sueltos (`374`, también con decimales).
/// Un número sin `:` son segundos, así que `6.14` vale 6,14 s (no 6 min 14 s).
/// Con `:`, los segundos deben ser < 60 y, en `h:mm:ss`, los minutos también.
/// Devuelve `None` si el texto está vacío, es negativo o no es válido.
pub(super) fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut total = 0.0;
    let last = parts.len() - 1;
    for (i, part) in parts.iter().enumerate() {
        let part = part.trim();
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return None;
        }
        let is_last = i == last;
        if !is_last && part.contains('.') {
            return None;
        }
        let v: f64 = part.parse().ok()?;
        if !v.is_finite() {
            return None;
        }
        // Mayor unidad (primera parte) sin tope; las demás < 60 si hay `:`.
        if parts.len() > 1 && i > 0 && v >= 60.0 {
            return None;
        }
        total = total * 60.0 + v;
    }
    Some(total)
}

/// Fracción de solape de dos rangos respecto al más corto (0.0 si no se tocan).
fn overlap_ratio(a: (f64, f64), b: (f64, f64)) -> f64 {
    let overlap = a.1.min(b.1) - a.0.max(b.0);
    let shorter = (a.1 - a.0).min(b.1 - b.0);
    if overlap <= 0.0 || shorter <= 0.0 {
        0.0
    } else {
        overlap / shorter
    }
}

/// Qué contiene el evento de un candidato: (hay kill, hay muerte).
fn event_flags(c: &CandidateSegment) -> (bool, bool) {
    match c.event.as_deref() {
        Some(e) => {
            let e = e.to_lowercase();
            (e.contains("kill"), e.contains("muerte"))
        }
        None => (false, false),
    }
}

/// Icono del evento de un candidato (⚔ kill, ☠ muerte).
fn event_icon(c: &CandidateSegment) -> &'static str {
    match event_flags(c) {
        (true, true) => "⚔☠",
        (true, false) => "⚔",
        (false, true) => "☠",
        _ => "",
    }
}

/// Título de un candidato: el evento del juego, las primeras palabras del
/// transcript o `Momento mm:ss`.
fn candidate_title(c: &CandidateSegment) -> String {
    if let Some(e) = c.event.as_deref().filter(|e| !e.is_empty()) {
        return e.chars().take(MAX_TITLE).collect();
    }
    let from_text = c.transcript.as_deref().map(|t| {
        let words: Vec<&str> = t.split_whitespace().take(6).collect();
        words.join(" ")
    });
    match from_text {
        Some(t) if !t.is_empty() => t.chars().take(MAX_TITLE).collect(),
        _ => format!("Momento {}", format_time(c.start_sec)),
    }
}

/// Recorta un texto a `max` caracteres añadiendo `…` si hace falta.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut s: String = text.chars().take(max).collect();
        s.push('…');
        s
    }
}

/// Calcula el rango de un clip manual alrededor de `moment`.
///
/// Con duración conocida (`> 0`) acota a `[0, duración]`. Error si queda vacío.
fn manual_range(
    moment: f64,
    before: f64,
    after: f64,
    duration: Option<f64>,
) -> Result<(f64, f64), String> {
    if let Some(d) = duration
        && moment > d
    {
        return Err(format!(
            "El momento está fuera del video (dura {}).",
            format_time(d)
        ));
    }
    let start = (moment - before.max(0.0)).max(0.0);
    let mut end = moment + after.max(0.0);
    if let Some(d) = duration {
        end = end.min(d);
    }
    if end - start < MIN_CLIP_SEC {
        return Err("El clip resultante es demasiado corto.".to_string());
    }
    Ok((start, end))
}

/// Inserta el clip manteniendo el orden por `start_sec`.
fn insert_sorted(review: &mut Vec<ReviewClip>, clip: ReviewClip) {
    let pos = review.partition_point(|c| c.suggestion.start_sec <= clip.suggestion.start_sec);
    review.insert(pos, clip);
}

impl StreamClipperApp {
    /// Duración conocida del video actual.
    fn known_duration(&self) -> Option<f64> {
        if self.saved_duration > 0.0 {
            Some(self.saved_duration)
        } else {
            self.video_duration.filter(|d| *d > 0.0)
        }
    }

    fn range_added(&self, start: f64, end: f64) -> bool {
        self.review.iter().any(|c| {
            overlap_ratio((start, end), (c.suggestion.start_sec, c.suggestion.end_sec))
                > OVERLAP_ADDED
        })
    }

    fn add_review_clip(&mut self, suggestion: ClipSuggestion) {
        insert_sorted(
            &mut self.review,
            ReviewClip {
                suggestion,
                selected: true,
                layout: None,
            },
        );
    }

    /// Añade a la revisión todos los momentos con kill (o muerte) aún no añadidos.
    fn add_all_events(&mut self, deaths: bool) {
        let picks: Vec<ClipSuggestion> = self
            .saved_candidates
            .iter()
            .filter(|c| {
                let (k, d) = event_flags(c);
                (if deaths { d } else { k }) && !self.range_added(c.start_sec, c.end_sec)
            })
            .map(|c| ClipSuggestion {
                start_sec: c.start_sec,
                end_sec: c.end_sec,
                title: candidate_title(c),
                reason: format!(
                    "Detectado en el juego: {}",
                    c.event.as_deref().unwrap_or_default()
                ),
            })
            .collect();
        for p in picks {
            self.add_review_clip(p);
        }
    }

    /// Botón de momentos detectados y formulario manual.
    pub(super) fn tools_section(&mut self, ui: &mut egui::Ui) {
        if self.is_running() || self.input.is_none() {
            return;
        }
        let has_cands = !self.saved_candidates.is_empty();
        let duration = self.known_duration();
        if !has_cands && duration.is_none() {
            return;
        }
        ui.add_space(8.0);
        if has_cands {
            ui.horizontal(|ui| {
                if ui
                    .button(format!(
                        "Ver momentos detectados ({})",
                        self.saved_candidates.len()
                    ))
                    .clicked()
                {
                    self.manual.show_candidates = true;
                }
            });
            let kills = self
                .saved_candidates
                .iter()
                .filter(|c| event_flags(c).0)
                .count();
            let deaths = self
                .saved_candidates
                .iter()
                .filter(|c| event_flags(c).1)
                .count();
            if kills + deaths > 0 {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            kills > 0,
                            egui::Button::new(format!("⚔ Añadir todas las kills ({kills})")),
                        )
                        .clicked()
                    {
                        self.add_all_events(false);
                    }
                    if ui
                        .add_enabled(
                            deaths > 0,
                            egui::Button::new(format!("☠ Añadir todas las muertes ({deaths})")),
                        )
                        .clicked()
                    {
                        self.add_all_events(true);
                    }
                });
            }
            ui.add_space(4.0);
        }
        if duration.is_some() {
            egui::CollapsingHeader::new("Añadir clip manual")
                .default_open(!self.review.is_empty())
                .show(ui, |ui| self.manual_form(ui, duration));
        }
        self.candidates_window(ui.ctx());
    }

    fn manual_form(&mut self, ui: &mut egui::Ui, duration: Option<f64>) {
        let mut add = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Momento:");
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.manual.time)
                    .hint_text("6:14")
                    .desired_width(80.0),
            );
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                add = true;
            }
            ui.label("Segundos antes:");
            ui.add(
                egui::DragValue::new(&mut self.manual.before)
                    .range(0.0..=600.0)
                    .speed(1.0),
            );
            ui.label("Segundos después:");
            ui.add(
                egui::DragValue::new(&mut self.manual.after)
                    .range(0.0..=600.0)
                    .speed(1.0),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Título (opcional):");
            ui.add(
                egui::TextEdit::singleline(&mut self.manual.title)
                    .char_limit(MAX_TITLE)
                    .desired_width(240.0),
            );
            if ui.button("Añadir").clicked() {
                add = true;
            }
        });
        ui.label(
            egui::RichText::new("Formato: mm:ss, h:mm:ss o segundos (374).")
                .small()
                .weak(),
        );
        if add {
            self.add_manual(duration);
        }
        if let Some(e) = &self.manual.error {
            ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
        }
    }

    fn add_manual(&mut self, duration: Option<f64>) {
        let Some(moment) = parse_time(&self.manual.time) else {
            self.manual.error = Some("Momento no válido. Usa mm:ss, h:mm:ss o segundos.".into());
            return;
        };
        match manual_range(moment, self.manual.before, self.manual.after, duration) {
            Ok((start_sec, end_sec)) => {
                let title = self.manual.title.trim();
                let title = if title.is_empty() {
                    format!("Jugada {}", format_time(moment))
                } else {
                    title.chars().take(MAX_TITLE).collect()
                };
                self.add_review_clip(ClipSuggestion {
                    start_sec,
                    end_sec,
                    title,
                    reason: "Añadido manualmente".to_string(),
                });
                self.manual.error = None;
                self.manual.title.clear();
            }
            Err(e) => self.manual.error = Some(e),
        }
    }

    fn candidates_window(&mut self, ctx: &egui::Context) {
        if !self.manual.show_candidates {
            return;
        }
        let mut open = true;
        let mut to_add: Option<usize> = None;
        egui::Window::new("Momentos detectados")
            .open(&mut open)
            .default_width(620.0)
            .default_height(480.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!(
                        "{} momentos detectados",
                        self.saved_candidates.len()
                    ));
                    ui.separator();
                    ui.label("Ordenar por:");
                    ui.selectable_value(&mut self.manual.sort, CandSort::Score, "Puntuación");
                    ui.selectable_value(&mut self.manual.sort, CandSort::Time, "Tiempo");
                    if self.saved_candidates.iter().any(|c| c.event.is_some()) {
                        ui.separator();
                        ui.checkbox(&mut self.manual.only_events, "Solo kills / muertes");
                    }
                });
                ui.separator();
                to_add = self.candidate_rows(ui);
            });
        if let Some(i) = to_add
            && let Some(c) = self.saved_candidates.get(i)
        {
            let suggestion = ClipSuggestion {
                start_sec: c.start_sec,
                end_sec: c.end_sec,
                title: candidate_title(c),
                reason: "Añadido manualmente desde momentos detectados".to_string(),
            };
            self.add_review_clip(suggestion);
        }
        self.manual.show_candidates = open;
    }

    /// Dibuja las filas; devuelve el índice del candidato a añadir, si se pulsó.
    fn candidate_rows(&self, ui: &mut egui::Ui) -> Option<usize> {
        let mut by_score: Vec<usize> = (0..self.saved_candidates.len()).collect();
        by_score.sort_by(|&a, &b| {
            self.saved_candidates[b]
                .score
                .total_cmp(&self.saved_candidates[a].score)
        });
        let mut rank = vec![0usize; by_score.len()];
        for (r, &i) in by_score.iter().enumerate() {
            rank[i] = r + 1;
        }
        let mut order = by_score;
        if self.manual.sort == CandSort::Time {
            order.sort_by(|&a, &b| {
                self.saved_candidates[a]
                    .start_sec
                    .total_cmp(&self.saved_candidates[b].start_sec)
            });
        }

        let mut to_add = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for i in order {
                    let c = &self.saved_candidates[i];
                    if self.manual.only_events && c.event.is_none() {
                        continue;
                    }
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.strong(format!("#{}", rank[i]));
                            ui.label(format!(
                                "{}–{}  ({})",
                                format_time(c.start_sec),
                                format_time(c.end_sec),
                                format_time(c.end_sec - c.start_sec)
                            ));
                            if let Some(ev) = &c.event {
                                ui.label(
                                    egui::RichText::new(format!("{} {ev}", event_icon(c))).strong(),
                                )
                                .on_hover_text("Hecho del juego detectado leyendo el K/D/A");
                            } else {
                                ui.label(format!("score {:.1}", c.score));
                                ui.label(format!("+{:.0} dB", c.peak_db - c.baseline_db));
                            }
                            if c.transcript.is_some() {
                                ui.label("🎤").on_hover_text("Transcrito con Whisper");
                            }
                            let added = self.range_added(c.start_sec, c.end_sec);
                            let label = if added {
                                "Ya añadido"
                            } else {
                                "Añadir a la revisión"
                            };
                            if ui.add_enabled(!added, egui::Button::new(label)).clicked() {
                                to_add = Some(i);
                            }
                        });
                        if let Some(t) = &c.transcript {
                            let short = truncate_chars(t, TRANSCRIPT_PREVIEW);
                            let resp = ui.add(
                                egui::Label::new(egui::RichText::new(short).small().italics())
                                    .wrap(),
                            );
                            if t.chars().count() > TRANSCRIPT_PREVIEW {
                                resp.on_hover_text(t);
                            }
                        }
                    });
                }
            });
        to_add
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_formats() {
        assert_eq!(parse_time("6:14"), Some(374.0));
        assert_eq!(parse_time("06:14"), Some(374.0));
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        assert_eq!(parse_time("374"), Some(374.0));
        assert_eq!(parse_time("  6:14 "), Some(374.0));
        assert_eq!(parse_time("6:14.5"), Some(374.5));
    }

    #[test]
    fn dot_is_decimal_seconds() {
        assert_eq!(parse_time("6.14"), Some(6.14));
    }

    #[test]
    fn rejects_invalid() {
        for bad in [
            "", " ", "abc", "-5", "6:75", "1:75:00", "1:2:3:4", ":30", "6:", "1.5:30", "nan", "inf",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn range_is_clamped() {
        assert_eq!(
            manual_range(374.0, 20.0, 10.0, Some(1000.0)),
            Ok((354.0, 384.0))
        );
        assert_eq!(manual_range(5.0, 20.0, 10.0, Some(1000.0)), Ok((0.0, 15.0)));
        assert_eq!(
            manual_range(995.0, 20.0, 10.0, Some(1000.0)),
            Ok((975.0, 1000.0))
        );
        assert_eq!(manual_range(995.0, 20.0, 10.0, None), Ok((975.0, 1005.0)));
        assert!(manual_range(2000.0, 20.0, 10.0, Some(1000.0)).is_err());
        assert!(manual_range(10.0, 0.0, 0.0, None).is_err());
    }

    #[test]
    fn overlap() {
        assert_eq!(overlap_ratio((0.0, 10.0), (20.0, 30.0)), 0.0);
        assert_eq!(overlap_ratio((0.0, 10.0), (5.0, 15.0)), 0.5);
        assert_eq!(overlap_ratio((0.0, 100.0), (10.0, 20.0)), 1.0);
    }

    #[test]
    fn inserts_in_order() {
        let mk = |s: f64| ReviewClip {
            suggestion: ClipSuggestion {
                start_sec: s,
                end_sec: s + 5.0,
                title: String::new(),
                reason: String::new(),
            },
            selected: true,
            layout: None,
        };
        let mut v = vec![mk(10.0), mk(50.0)];
        insert_sorted(&mut v, mk(30.0));
        insert_sorted(&mut v, mk(0.0));
        let starts: Vec<f64> = v.iter().map(|c| c.suggestion.start_sec).collect();
        assert_eq!(starts, vec![0.0, 10.0, 30.0, 50.0]);
    }

    #[test]
    fn title_from_transcript() {
        let mut c = CandidateSegment {
            id: 1,
            start_sec: 374.0,
            end_sec: 400.0,
            duration_sec: 26.0,
            peak_db: 0.0,
            mean_db: 0.0,
            baseline_db: 0.0,
            score: 1.0,
            transcript: Some("triple kill  vamos que si señores esto es otra cosa".into()),
            event: None,
        };
        assert_eq!(candidate_title(&c), "triple kill vamos que si señores");
        c.transcript = None;
        assert_eq!(candidate_title(&c), "Momento 06:14");
    }
}
