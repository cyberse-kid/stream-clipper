//! Barra de progreso del editor de diseño vertical: clic o arrastre para ir a
//! cualquier momento y, si se edita un clip, dos asas de ENTRADA/SALIDA para
//! recortarlo (como el editor de clips de Twitch).
//!
//! La lógica (mapeo x <-> tiempo, asas, "Ir a") es pura y está probada;
//! `timeline_bar` solo dibuja y traduce el ratón a eventos.

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, pos2, vec2};

use super::format_time;

/// Margen (s) que se muestra antes y después de un clip.
pub const CLIP_MARGIN_SEC: f64 = 30.0;
/// Duración mínima de un clip al recortar con las asas (s).
pub const MIN_CLIP_SEC: f64 = 3.0;
/// Margen horizontal interior de la barra (para que quepan las asas).
const PAD: f32 = 10.0;
/// Radio de captura de las asas (px).
const GRAB: f32 = 12.0;
const BAR_H: f32 = 44.0;
const ACCENT: Color32 = Color32::from_rgb(145, 71, 255);

// ---------------------------------------------------------------------------
// Lógica pura
// ---------------------------------------------------------------------------

fn clampf(x: f64, lo: f64, hi: f64) -> f64 {
    x.max(lo).min(hi.max(lo))
}

/// Posición x de `t` en una barra `[min, max]` que ocupa `left..left+width`.
pub fn time_to_x(t: f64, min: f64, max: f64, left: f32, width: f32) -> f32 {
    let span = max - min;
    if !(span.is_finite() && span > 0.0) {
        return left;
    }
    left + (((t - min) / span).clamp(0.0, 1.0) as f32) * width
}

/// Tiempo que corresponde a la posición x (acotado al rango).
pub fn x_to_time(x: f32, min: f64, max: f64, left: f32, width: f32) -> f64 {
    if width <= 0.0 || max.is_nan() || min.is_nan() || max <= min {
        return min;
    }
    let f = f64::from(((x - left) / width).clamp(0.0, 1.0));
    min + f * (max - min)
}

/// Rango visible de la barra para un clip: ±`CLIP_MARGIN_SEC` acotado al
/// video `[0, duration]`.
pub fn view_range(clip: Option<(f64, f64)>, duration: f64) -> (f64, f64) {
    match clip {
        Some((a, b)) => (
            (a - CLIP_MARGIN_SEC).max(0.0),
            (b + CLIP_MARGIN_SEC).min(duration.max(b)),
        ),
        None => (0.0, duration.max(0.1)),
    }
}

/// Asa de la barra.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    In,
    Out,
}

/// Mueve un asa al instante `t` sin salir de `[vmin, vmax]` y respetando
/// `min_len` entre entrada y salida.
pub fn move_handle(
    h: Handle,
    t: f64,
    (a, b): (f64, f64),
    vmin: f64,
    vmax: f64,
    min_len: f64,
) -> (f64, f64) {
    match h {
        Handle::In => (clampf(t, vmin, (b - min_len).min(vmax)), b),
        Handle::Out => (a, clampf(t, (a + min_len).max(vmin), vmax)),
    }
}

/// Asa más cercana a `x` dentro de `radius` px (`None` si ninguna).
pub fn pick_handle(x: f32, in_x: f32, out_x: f32, radius: f32) -> Option<Handle> {
    let (di, dr) = ((x - in_x).abs(), (x - out_x).abs());
    if di > radius && dr > radius {
        return None;
    }
    // Si se solapan (clip muy corto) decide a qué lado del punto medio está.
    if di < dr || (di == dr && x <= in_x) {
        Some(Handle::In)
    } else {
        Some(Handle::Out)
    }
}

/// Interpreta "ss", "mm:ss" o "h:mm:ss" (el último número admite decimales).
pub fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut total = 0.0;
    for (i, p) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let v: f64 = if last {
            if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit() || c == '.') {
                return None;
            }
            p.parse().ok()?
        } else {
            if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            p.parse::<u32>().ok().map(f64::from)?
        };
        // Con más de un componente, minutos y segundos deben ser < 60.
        if parts.len() > 1 && i > 0 && v >= 60.0 {
            return None;
        }
        total = total * 60.0 + v;
    }
    total.is_finite().then_some(total)
}

/// Salto de teclado: `t + delta` acotado a `[min, max]`.
pub fn step_time(t: f64, delta: f64, min: f64, max: f64) -> f64 {
    clampf(t + delta, min, max)
}

/// Aviso si el clip supera la duración máxima configurada (se permite).
pub fn length_warning(len: f64, max_clip_sec: f64) -> Option<String> {
    (len > max_clip_sec + 0.05).then(|| {
        format!(
            "El clip dura {:.0} s y supera el máximo configurado ({:.0} s). Se permite.",
            len, max_clip_sec
        )
    })
}

// ---------------------------------------------------------------------------
// Widget
// ---------------------------------------------------------------------------

/// Datos que dibuja la barra.
pub struct Model {
    pub view_min: f64,
    pub view_max: f64,
    pub time: f64,
    /// Tramo del clip (entrada, salida); `None`: sin asas.
    pub clip: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// Clic sin arrastre.
    Click,
    DragStart,
    Drag,
    DragEnd,
}

/// Qué ha pasado en la barra este fotograma.
pub struct BarOutput {
    pub phase: Phase,
    /// Nuevo instante del cabezal (o del asa que se arrastra).
    pub time: Option<f64>,
    /// Tramo del clip actualizado si se movió un asa.
    pub clip: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Copy)]
enum BarDrag {
    Head,
    Handle(Handle),
}

#[derive(Default)]
pub struct BarState {
    drag: Option<BarDrag>,
    last_time: Option<f64>,
}

pub fn timeline_bar(ui: &mut egui::Ui, state: &mut BarState, m: &Model) -> BarOutput {
    let (rect, resp) = ui.allocate_exact_size(
        vec2(ui.available_width().max(60.0), BAR_H),
        Sense::click_and_drag(),
    );
    let track = Rect::from_min_max(
        pos2(rect.left() + PAD, rect.top() + 6.0),
        pos2(rect.right() - PAD, rect.bottom() - 14.0),
    );
    let (left, width) = (track.left(), track.width());
    let to_x = |t: f64| time_to_x(t, m.view_min, m.view_max, left, width);
    let to_t = |x: f32| x_to_time(x, m.view_min, m.view_max, left, width);
    let handle_xs = m.clip.map(|(a, b)| (to_x(a), to_x(b)));

    let mut out = BarOutput {
        phase: Phase::Idle,
        time: None,
        clip: None,
    };
    let pointer = ui.input(|i| i.pointer.latest_pos());
    let pick = |x: f32| handle_xs.and_then(|(ix, ox)| pick_handle(x, ix, ox, GRAB));

    if resp.hovered() || resp.dragged() {
        let over_handle = match (state.drag, pointer) {
            (Some(BarDrag::Handle(_)), _) => true,
            (_, Some(p)) => pick(p.x).is_some(),
            _ => false,
        };
        ui.ctx().set_cursor_icon(if over_handle {
            egui::CursorIcon::ResizeHorizontal
        } else {
            egui::CursorIcon::PointingHand
        });
    }

    let apply = |drag: BarDrag, x: f32, out: &mut BarOutput| {
        let t = to_t(x);
        match (drag, m.clip) {
            (BarDrag::Handle(h), Some(c)) => {
                let new = move_handle(h, t, c, m.view_min, m.view_max, MIN_CLIP_SEC);
                out.clip = Some(new);
                out.time = Some(if h == Handle::In { new.0 } else { new.1 });
            }
            _ => out.time = Some(t),
        }
    };

    if resp.drag_started() {
        let origin = ui.input(|i| i.pointer.press_origin()).or(pointer);
        if let Some(p) = origin {
            let kind = pick(p.x).map_or(BarDrag::Head, BarDrag::Handle);
            state.drag = Some(kind);
            out.phase = Phase::DragStart;
            apply(kind, pointer.map_or(p.x, |q| q.x), &mut out);
        }
    } else if resp.dragged() {
        if let (Some(kind), Some(p)) = (state.drag, pointer) {
            out.phase = Phase::Drag;
            apply(kind, p.x, &mut out);
        }
    } else if resp.drag_stopped() {
        if state.drag.take().is_some() {
            out.phase = Phase::DragEnd;
            out.time = state.last_time;
        }
    } else if resp.clicked()
        && let Some(p) = resp.interact_pointer_pos()
    {
        out.phase = Phase::Click;
        out.time = Some(to_t(p.x));
    }
    if let Some(t) = out.time
        && out.phase != Phase::DragEnd
    {
        state.last_time = Some(t);
    }

    // --- Dibujo (con el estado ya actualizado) ---
    let clip = out.clip.or(m.clip);
    let head_t = out.time.unwrap_or(m.time);
    let painter = ui.painter_at(rect);
    painter.rect_filled(track, 3.0, Color32::from_gray(38));
    if let Some((a, b)) = clip {
        let seg = Rect::from_min_max(pos2(to_x(a), track.top()), pos2(to_x(b), track.bottom()));
        painter.rect_filled(seg, 0.0, ACCENT.gamma_multiply(0.55));
        painter.rect_stroke(seg, 0.0, Stroke::new(2.0, ACCENT), egui::StrokeKind::Inside);
        for (x, label) in [(seg.left(), "◀"), (seg.right(), "▶")] {
            let h =
                Rect::from_center_size(pos2(x, track.center().y), vec2(10.0, track.height() + 6.0));
            painter.rect_filled(h, 3.0, Color32::WHITE);
            painter.text(
                h.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(8.0),
                Color32::from_gray(60),
            );
        }
    }
    let font = egui::FontId::proportional(11.0);
    painter.text(
        pos2(track.left(), rect.bottom() - 1.0),
        egui::Align2::LEFT_BOTTOM,
        format_time(m.view_min),
        font.clone(),
        Color32::from_gray(150),
    );
    painter.text(
        pos2(track.right(), rect.bottom() - 1.0),
        egui::Align2::RIGHT_BOTTOM,
        format_time(m.view_max),
        font,
        Color32::from_gray(150),
    );
    let hx = to_x(head_t);
    painter.line_segment(
        [pos2(hx, rect.top() + 1.0), pos2(hx, track.bottom() + 3.0)],
        Stroke::new(2.0, Color32::WHITE),
    );
    painter.circle_filled(Pos2::new(hx, rect.top() + 4.0), 4.5, Color32::WHITE);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_time_roundtrip_and_clamp() {
        let (min, max, left, w) = (100.0, 200.0, 10.0, 500.0);
        assert_eq!(time_to_x(100.0, min, max, left, w), 10.0);
        assert_eq!(time_to_x(200.0, min, max, left, w), 510.0);
        assert_eq!(time_to_x(150.0, min, max, left, w), 260.0);
        // Fuera de rango se acota.
        assert_eq!(time_to_x(50.0, min, max, left, w), 10.0);
        assert_eq!(time_to_x(999.0, min, max, left, w), 510.0);
        assert!((x_to_time(260.0, min, max, left, w) - 150.0).abs() < 1e-9);
        assert_eq!(x_to_time(-50.0, min, max, left, w), 100.0);
        assert_eq!(x_to_time(9999.0, min, max, left, w), 200.0);
        for t in [100.0, 123.4, 199.9] {
            let x = time_to_x(t, min, max, left, w);
            assert!((x_to_time(x, min, max, left, w) - t).abs() < 1e-3);
        }
        // Rango degenerado.
        assert_eq!(time_to_x(5.0, 10.0, 10.0, 3.0, 100.0), 3.0);
        assert_eq!(x_to_time(50.0, 10.0, 10.0, 3.0, 100.0), 10.0);
        assert_eq!(x_to_time(50.0, 0.0, 10.0, 3.0, 0.0), 0.0);
    }

    #[test]
    fn view_range_has_margin_inside_video() {
        assert_eq!(view_range(Some((100.0, 130.0)), 1000.0), (70.0, 160.0));
        assert_eq!(view_range(Some((10.0, 40.0)), 1000.0), (0.0, 70.0));
        assert_eq!(view_range(Some((100.0, 130.0)), 140.0), (70.0, 140.0));
        assert_eq!(view_range(None, 7200.0), (0.0, 7200.0));
    }

    #[test]
    fn handles_respect_limits_and_min_length() {
        let c = (100.0, 130.0);
        // Entrada: no pasa de salida - 3 s ni baja del inicio de la vista.
        assert_eq!(
            move_handle(Handle::In, 110.0, c, 70.0, 160.0, 3.0),
            (110.0, 130.0)
        );
        assert_eq!(
            move_handle(Handle::In, 500.0, c, 70.0, 160.0, 3.0),
            (127.0, 130.0)
        );
        assert_eq!(
            move_handle(Handle::In, 0.0, c, 70.0, 160.0, 3.0),
            (70.0, 130.0)
        );
        // Salida: no baja de entrada + 3 s ni pasa del fin de la vista.
        assert_eq!(
            move_handle(Handle::Out, 120.0, c, 70.0, 160.0, 3.0),
            (100.0, 120.0)
        );
        assert_eq!(
            move_handle(Handle::Out, 0.0, c, 70.0, 160.0, 3.0),
            (100.0, 103.0)
        );
        assert_eq!(
            move_handle(Handle::Out, 999.0, c, 70.0, 160.0, 3.0),
            (100.0, 160.0)
        );
        // Pegado al borde de la vista no se rompe el mínimo ni entra en pánico.
        let (a, b) = move_handle(Handle::Out, 0.0, (158.0, 160.0), 70.0, 160.0, 3.0);
        assert_eq!(a, 158.0);
        assert!(b >= a);
    }

    #[test]
    fn pick_handle_nearest_within_radius() {
        assert_eq!(pick_handle(100.0, 100.0, 300.0, 12.0), Some(Handle::In));
        assert_eq!(pick_handle(305.0, 100.0, 300.0, 12.0), Some(Handle::Out));
        assert_eq!(pick_handle(200.0, 100.0, 300.0, 12.0), None);
        // Solapadas: gana la más cercana; en empate, según el lado.
        assert_eq!(pick_handle(103.0, 100.0, 108.0, 12.0), Some(Handle::In));
        assert_eq!(pick_handle(107.0, 100.0, 108.0, 12.0), Some(Handle::Out));
        assert_eq!(pick_handle(100.0, 100.0, 100.0, 12.0), Some(Handle::In));
        assert_eq!(pick_handle(110.0, 100.0, 100.0, 12.0), Some(Handle::Out));
    }

    #[test]
    fn parse_time_accepts_common_forms() {
        assert_eq!(parse_time("90"), Some(90.0));
        assert_eq!(parse_time("1:30"), Some(90.0));
        assert_eq!(parse_time(" 01:30 "), Some(90.0));
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        assert_eq!(parse_time("0:05.5"), Some(5.5));
        assert_eq!(parse_time("12.25"), Some(12.25));
        assert_eq!(parse_time("0"), Some(0.0));
        for bad in [
            "", "  ", "abc", "1:", ":30", "1:60", "1:2:3:4", "-5", "1:-5", "1::2", "1:70:00",
            "1e3", ".",
        ] {
            let r = parse_time(bad);
            // "." y "1:60"... deben fallar; "." parsea como error de f64.
            assert!(r.is_none(), "{bad:?} -> {r:?}");
        }
    }

    #[test]
    fn step_and_warning() {
        assert_eq!(step_time(10.0, 1.0, 0.0, 100.0), 11.0);
        assert_eq!(step_time(10.0, -5.0, 8.0, 100.0), 8.0);
        assert_eq!(step_time(99.0, 5.0, 0.0, 100.0), 100.0);
        assert!(length_warning(45.0, 60.0).is_none());
        assert!(length_warning(60.0, 60.0).is_none());
        assert!(length_warning(75.0, 60.0).is_some());
    }
}
