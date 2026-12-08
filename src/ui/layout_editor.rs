//! Editor visual "Diseño vertical": mueve y redimensiona las zonas de juego
//! (cian) y webcam (rosa) sobre un fotograma de la fuente y muestra al
//! instante el resultado 9:16 dividido. Equivale al "Diseño de retrato" del
//! editor de clips de Twitch.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

use eframe::egui::{self, Color32, Key, Modifiers, Pos2, Rect, Vec2, pos2, vec2};

use super::timeline::{self, BarState, Phase};
use super::{StreamClipperApp, format_time};
use crate::media::FfmpegPaths;
use crate::media::frame::extract_frame_rgba_sized;
use crate::media::player::{
    Player, PlayerEvent, PlayerSpec, SEEK_DEBOUNCE, SeekMode, SeekWorker, Wake, debounce_ready,
};
use crate::media::sound::{self, AudioOut};
use crate::models::{NormRect, OutputFormat, PortraitLayout};

/// Resolución del fotograma del editor (se escala sin conservar el aspecto).
const EDIT_W: usize = 960;
const EDIT_H: usize = 540;
/// Tamaño mínimo (fracción del fotograma) de una zona al redimensionar.
const MIN_RECT: f32 = 0.05;
/// Lado (px) de las asas de las esquinas.
const HANDLE: f32 = 12.0;
/// Salto de teclado (s) con ←/→ y con Mayús.
const KEY_STEP: f64 = 1.0;
const KEY_STEP_BIG: f64 = 5.0;
const CYAN: Color32 = Color32::from_rgb(0, 220, 255);
const PINK: Color32 = Color32::from_rgb(255, 80, 200);
/// Webcam por defecto si se pasa a "Dividido" sin ninguna marcada.
const FALLBACK_CAM: NormRect = NormRect {
    x: 0.72,
    y: 0.72,
    w: 0.27,
    h: 0.26,
};

// ---------------------------------------------------------------------------
// Geometría pura (pantalla <-> normalizado, mover, redimensionar, acotar)
// ---------------------------------------------------------------------------

/// Esquina de un rectángulo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    const ALL: [Corner; 4] = [
        Corner::TopLeft,
        Corner::TopRight,
        Corner::BottomLeft,
        Corner::BottomRight,
    ];

    /// Signos (x, y) de la dirección desde el centro hacia la esquina.
    fn dir(self) -> (f32, f32) {
        match self {
            Corner::TopLeft => (-1.0, -1.0),
            Corner::TopRight => (1.0, -1.0),
            Corner::BottomLeft => (-1.0, 1.0),
            Corner::BottomRight => (1.0, 1.0),
        }
    }

    /// Posición de la esquina en `r`.
    fn point(self, r: NormRect) -> Pos2 {
        let (sx, sy) = self.dir();
        pos2(
            if sx > 0.0 { r.x + r.w } else { r.x },
            if sy > 0.0 { r.y + r.h } else { r.y },
        )
    }

    fn opposite(self) -> Corner {
        match self {
            Corner::TopLeft => Corner::BottomRight,
            Corner::TopRight => Corner::BottomLeft,
            Corner::BottomLeft => Corner::TopRight,
            Corner::BottomRight => Corner::TopLeft,
        }
    }

    fn cursor(self) -> egui::CursorIcon {
        match self {
            Corner::TopLeft | Corner::BottomRight => egui::CursorIcon::ResizeNwSe,
            Corner::TopRight | Corner::BottomLeft => egui::CursorIcon::ResizeNeSw,
        }
    }
}

/// Rectángulo normalizado -> rectángulo en pantalla dentro de `area`.
fn norm_to_screen(r: NormRect, area: Rect) -> Rect {
    Rect::from_min_size(
        pos2(
            area.left() + r.x * area.width(),
            area.top() + r.y * area.height(),
        ),
        vec2(r.w * area.width(), r.h * area.height()),
    )
}

/// Punto de pantalla -> normalizado (sin acotar).
fn screen_to_norm_raw(p: Pos2, area: Rect) -> Pos2 {
    if area.width() <= 0.0 || area.height() <= 0.0 {
        return pos2(0.0, 0.0);
    }
    pos2(
        (p.x - area.left()) / area.width(),
        (p.y - area.top()) / area.height(),
    )
}

/// Punto de pantalla -> normalizado acotado a 0..1.
fn screen_to_norm(p: Pos2, area: Rect) -> Pos2 {
    let n = screen_to_norm_raw(p, area);
    pos2(n.x.clamp(0.0, 1.0), n.y.clamp(0.0, 1.0))
}

/// Desplaza `start` por `delta` (normalizado) sin salirse de 0..1.
fn move_rect(start: NormRect, delta: Vec2) -> NormRect {
    let w = start.w.clamp(0.0, 1.0);
    let h = start.h.clamp(0.0, 1.0);
    NormRect {
        x: (start.x + delta.x).clamp(0.0, 1.0 - w),
        y: (start.y + delta.y).clamp(0.0, 1.0 - h),
        w,
        h,
    }
}

/// Redimensiona `start` arrastrando `corner` hasta `pointer` (normalizado)
/// con la esquina opuesta fija y la proporción en píxeles
/// `target_aspect_px` bloqueada (`src_aspect` = ancho/alto de la fuente).
/// El resultado queda dentro de 0..1 y no baja de `MIN_RECT`.
fn resize_from_corner(
    start: NormRect,
    corner: Corner,
    pointer: Pos2,
    target_aspect_px: f32,
    src_aspect: f32,
) -> NormRect {
    let valid = |v: f32| v.is_finite() && v > 0.0;
    // Ancho normalizado por unidad de alto normalizado.
    let k = if valid(target_aspect_px) && valid(src_aspect) {
        target_aspect_px / src_aspect
    } else if start.h > 0.0 && start.w > 0.0 {
        start.w / start.h
    } else {
        1.0
    };
    let anchor = corner.opposite().point(start);
    let (sx, sy) = corner.dir();
    let room_x = if sx > 0.0 { 1.0 - anchor.x } else { anchor.x };
    let room_y = if sy > 0.0 { 1.0 - anchor.y } else { anchor.y };
    let dx = ((pointer.x - anchor.x) * sx).max(0.0);
    let dy = ((pointer.y - anchor.y) * sy).max(0.0);
    let min_w = MIN_RECT.max(MIN_RECT * k);
    let max_w = room_x.min(room_y * k).max(0.0);
    let w = dx.max(dy * k).max(min_w).min(max_w);
    let h = w / k;
    NormRect {
        x: if sx > 0.0 { anchor.x } else { anchor.x - w },
        y: if sy > 0.0 { anchor.y } else { anchor.y - h },
        w,
        h,
    }
}

/// `cam_fraction` que corresponde a que el divisor esté en la ordenada `y`
/// de la vista previa `preview`. Acotado al rango permitido.
fn fraction_from_divider(y: f32, preview: Rect, cam_on_top: bool) -> f32 {
    if preview.height() <= 0.0 {
        return PortraitLayout::DEFAULT_CAM_FRACTION;
    }
    let f = if cam_on_top {
        (y - preview.top()) / preview.height()
    } else {
        (preview.bottom() - y) / preview.height()
    };
    PortraitLayout::clamp_fraction(f)
}

/// Franjas `(webcam, juego)` de la vista previa según el diseño.
fn preview_slots(layout: &PortraitLayout, preview: Rect) -> (Option<Rect>, Rect) {
    let (cam_px, _) = layout.slot_sizes();
    if layout.cam.is_none() || cam_px == 0 {
        return (None, preview);
    }
    let cam_h = preview.height() * cam_px as f32 / PortraitLayout::CANVAS_H as f32;
    if layout.cam_on_top {
        let split = preview.top() + cam_h;
        (
            Some(Rect::from_min_max(
                preview.min,
                pos2(preview.right(), split),
            )),
            Rect::from_min_max(pos2(preview.left(), split), preview.max),
        )
    } else {
        let split = preview.bottom() - cam_h;
        (
            Some(Rect::from_min_max(pos2(preview.left(), split), preview.max)),
            Rect::from_min_max(preview.min, pos2(preview.right(), split)),
        )
    }
}

/// Rectángulo normalizado como UV de textura.
fn uv_of(r: NormRect) -> Rect {
    Rect::from_min_size(pos2(r.x, r.y), vec2(r.w, r.h))
}

/// Mayor rectángulo de proporción `aspect` que cabe en `avail`, alineado
/// arriba a la izquierda en `origin`.
fn fit_size(avail: Vec2, aspect: f32) -> Vec2 {
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        16.0 / 9.0
    };
    let w = avail.x.max(1.0);
    let h = avail.y.max(1.0);
    if w / h > aspect {
        vec2(h * aspect, h)
    } else {
        vec2(w, w / aspect)
    }
}

// ---------------------------------------------------------------------------
// Estado del editor
// ---------------------------------------------------------------------------

/// Qué diseño se está editando.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Target {
    /// Diseño general (`AppConfig::portrait_layout`).
    #[default]
    Global,
    /// Diseño propio del clip `i` de la revisión.
    Clip(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Game,
    Cam,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragKind {
    Move,
    Resize(Corner),
}

#[derive(Debug, Clone, Copy)]
struct Drag {
    which: Which,
    kind: DragKind,
    start: NormRect,
    /// Puntero (normalizado, sin acotar) al empezar.
    ptr: Pos2,
}

/// Resultado del hilo de carga inicial (sonda + primer fotograma).
struct Loaded {
    /// Aspecto y duración de la fuente.
    probe: Option<(f32, Option<f64>)>,
    time: f64,
    frame: Result<Vec<u8>, String>,
}

#[derive(Default)]
pub(super) struct LayoutEditor {
    open: bool,
    target: Target,
    paths: Option<FfmpegPaths>,
    input: PathBuf,
    /// Diseño de partida (None: derivar de `cfg_cam` al conocer el aspecto).
    start: Option<PortraitLayout>,
    /// Webcam configurada (para "Restablecer" y para pasar a "Dividido").
    cfg_cam: Option<NormRect>,
    /// Aspecto (ancho/alto) de la fuente; `None` hasta que se conoce.
    src_aspect: Option<f32>,
    layout: PortraitLayout,
    texture: Option<egui::TextureHandle>,
    /// Carga inicial en curso.
    rx: Option<Receiver<Loaded>>,
    error: Option<String>,
    /// Posición del cabezal (s del VOD).
    time: f64,
    duration: Option<f64>,
    /// Rango que cubre la barra.
    view_min: f64,
    view_max: f64,
    /// Tramo del clip (entrada, salida); `None` en el editor global.
    clip: Option<(f64, f64)>,
    orig_clip: Option<(f64, f64)>,
    max_clip_sec: f64,
    playing: bool,
    repeat: bool,
    player: Option<Player>,
    /// Salida de audio (se abre al primer play) y aviso si no hay.
    audio: Option<AudioOut>,
    audio_tried: bool,
    audio_warn: Option<String>,
    seeker: Option<SeekWorker>,
    wake: Option<Wake>,
    /// Última petición de fotograma suelto y última aplicada.
    seek_id: u64,
    seek_shown: u64,
    last_seek_req: Option<Instant>,
    /// Instante arrastrado pendiente de pedir (debounce).
    pending_seek: Option<f64>,
    scrubbing: bool,
    resume_after: bool,
    bar: BarState,
    goto_text: String,
    drag: Option<Drag>,
}

enum Action {
    None,
    Save,
    ApplyAll,
    Cancel,
}

impl LayoutEditor {
    /// Hay trabajo pendiente (para repintar).
    pub(super) fn busy(&self) -> bool {
        self.open
            && (self.rx.is_some()
                || self.playing
                || self.pending_seek.is_some()
                || self.seek_id != self.seek_shown)
    }

    fn rect_of(&self, w: Which) -> Option<NormRect> {
        match w {
            Which::Game => Some(self.layout.game),
            Which::Cam => self.layout.cam,
        }
    }

    fn set_rect(&mut self, w: Which, r: NormRect) {
        match w {
            Which::Game => self.layout.game = r,
            Which::Cam => self.layout.cam = Some(r),
        }
    }

    fn aspect_of(&self, w: Which) -> f32 {
        match w {
            Which::Game => self.layout.slot_aspect_game(),
            Which::Cam => self.layout.slot_aspect_cam(),
        }
    }

    fn aspect(&self) -> f32 {
        self.src_aspect.unwrap_or(16.0 / 9.0)
    }

    fn renormalize(&mut self) {
        self.layout = self.layout.normalized(self.aspect());
    }

    /// Diseño por defecto con la webcam configurada; `split` fuerza webcam.
    fn default_layout(&self, split: bool) -> PortraitLayout {
        let a = self.aspect();
        let cam = self.cfg_cam.or(split.then_some(FALLBACK_CAM));
        PortraitLayout::default_for(cam, a)
    }

    fn set_split(&mut self, split: bool) {
        if split == self.layout.cam.is_some() {
            return;
        }
        if split {
            let cam = self.cfg_cam.unwrap_or(FALLBACK_CAM);
            self.layout.cam = Some(cam);
        } else {
            self.layout.cam = None;
        }
        self.renormalize();
    }

    // --- Reproducción y búsqueda -------------------------------------------

    fn clamp_time(&self, t: f64) -> f64 {
        t.max(self.view_min).min(self.view_max.max(self.view_min))
    }

    /// Inicio del rango reproducible (entrada del clip o inicio de la barra).
    fn range_start(&self) -> f64 {
        self.clip.map_or(self.view_min, |c| c.0)
    }

    /// Fin de la reproducción desde el cabezal actual.
    fn play_end(&self) -> f64 {
        match self.clip {
            Some((_, b)) if self.time < b - 0.05 => b,
            _ => self.view_max,
        }
    }

    /// Detiene la reproducción (conserva el último fotograma y su tiempo).
    fn pause(&mut self) {
        if let Some(mut p) = self.player.take() {
            p.stop();
        }
        self.playing = false;
    }

    /// Libera ffmpeg y los hilos al cerrar el editor.
    fn shutdown(&mut self) {
        self.pause();
        self.audio = None;
        self.seeker = None;
        self.pending_seek = None;
    }

    fn play_from(&mut self, t: f64) {
        self.time = self.clamp_time(t);
        self.play();
    }

    fn play(&mut self) {
        self.pause();
        let Some(paths) = self.paths.clone() else {
            return;
        };
        if self.time >= self.play_end() - 0.1 {
            self.time = self.range_start();
        }
        self.pending_seek = None;
        if self.audio.is_none() && !self.audio_tried {
            self.audio_tried = true;
            match AudioOut::open() {
                Ok(a) => self.audio = Some(a),
                Err(_) => self.audio_warn = Some("Sin salida de audio".into()),
            }
        }
        let spec = PlayerSpec {
            paths,
            input: self.input.clone(),
            start: self.time,
            end: Some(self.play_end()),
            w: EDIT_W,
            h: EDIT_H,
            audio: self.audio.as_ref().map(AudioOut::handle),
        };
        match Player::start(spec, self.wake.clone()) {
            Ok(p) => {
                self.player = Some(p);
                self.playing = true;
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn toggle_play(&mut self) {
        if self.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Pide un fotograma suelto (sustituye peticiones anteriores).
    fn seek_to(&mut self, t: f64, mode: SeekMode) {
        let Some(sk) = &self.seeker else { return };
        self.seek_id += 1;
        sk.request(self.seek_id, t, mode);
        self.last_seek_req = Some(Instant::now());
        self.pending_seek = None;
    }

    /// Mientras se arrastra: pide con debounce el fotograma rápido.
    fn scrub_to(&mut self, t: f64) {
        self.time = self.clamp_time(t);
        if debounce_ready(self.last_seek_req.map(|i| i.elapsed()), SEEK_DEBOUNCE) {
            self.seek_to(self.time, SeekMode::Fast);
        } else {
            self.pending_seek = Some(self.time);
        }
    }

    /// Salta a `t`: si reproduce, continúa desde ahí; si no, fotograma exacto.
    fn jump(&mut self, t: f64) {
        let t = self.clamp_time(t);
        if self.playing {
            self.play_from(t);
        } else {
            self.time = t;
            self.seek_to(t, SeekMode::Precise);
        }
    }

    /// Muestra un fotograma RGBA en la textura del editor.
    fn show_frame(&mut self, ctx: &egui::Context, rgba: &[u8]) {
        if rgba.len() != EDIT_W * EDIT_H * 4 {
            return;
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([EDIT_W, EDIT_H], rgba);
        match &mut self.texture {
            Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
            None => {
                self.texture =
                    Some(ctx.load_texture("layout_frame", img, egui::TextureOptions::LINEAR));
            }
        }
    }

    fn on_loaded(&mut self, ctx: &egui::Context, loaded: Loaded) {
        if let Some((aspect, duration)) = loaded.probe {
            self.src_aspect = Some(aspect);
            let fallback = self
                .clip
                .map_or(3600.0, |c| c.1 + timeline::CLIP_MARGIN_SEC);
            let dur = duration.unwrap_or(fallback.max(loaded.time));
            self.duration = Some(dur);
            let (a, b) = timeline::view_range(self.clip, dur);
            self.view_min = a;
            self.view_max = b;
            self.layout = self
                .start
                .unwrap_or_else(|| self.default_layout(false))
                .normalized(aspect);
        }
        self.time = self.clamp_time(loaded.time);
        match loaded.frame {
            Ok(rgba) => {
                self.show_frame(ctx, &rgba);
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Recoge cargas, fotogramas de reproducción y de búsqueda.
    fn pump(&mut self, ctx: &egui::Context) {
        if self.wake.is_none() {
            let c = ctx.clone();
            self.wake = Some(Arc::new(move || c.request_repaint()));
        }
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(loaded) => {
                    self.rx = None;
                    self.on_loaded(ctx, loaded);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.rx = None;
                    self.error = Some("Falló la extracción del fotograma.".into());
                }
            }
        }
        if self.src_aspect.is_none() {
            return;
        }
        if self.seeker.is_none()
            && let Some(paths) = self.paths.clone()
        {
            self.seeker = Some(SeekWorker::start(
                paths,
                self.input.clone(),
                EDIT_W,
                EDIT_H,
                self.wake.clone(),
            ));
        }

        // Reproducción: nos quedamos con el último fotograma recibido.
        let mut last: Option<(f64, Vec<u8>)> = None;
        let mut ended = false;
        if let Some(p) = &self.player {
            loop {
                match p.try_recv() {
                    Ok(PlayerEvent::Frame { time, rgba }) => last = Some((time, rgba)),
                    Ok(PlayerEvent::Ended) => {
                        ended = true;
                        break;
                    }
                    Ok(PlayerEvent::Failed(e)) => {
                        self.error = Some(e);
                        ended = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        if let Some((t, rgba)) = last {
            self.time = t;
            self.show_frame(ctx, &rgba);
        }
        if ended && self.player.is_some() {
            let again = self.repeat && self.error.is_none();
            self.pause();
            if again {
                self.play_from(self.range_start());
            } else if self.error.is_none() {
                // Fin del rango: el cabezal queda en el final.
                self.time = self.time.max(self.play_end().min(self.view_max));
            }
        }

        // Búsqueda: aplicamos el resultado más reciente (si no se reproduce).
        let mut newest = None;
        if let Some(sk) = &self.seeker {
            while let Ok(r) = sk.try_recv() {
                self.seek_shown = self.seek_shown.max(r.id);
                newest = Some(r);
            }
        }
        if let Some(r) = newest
            && !self.playing
        {
            match r.frame {
                Ok(rgba) => {
                    self.show_frame(ctx, &rgba);
                    self.error = None;
                }
                Err(e) => self.error = Some(e),
            }
        }
        // Petición diferida del arrastre (debounce).
        if let Some(t) = self.pending_seek {
            if self.scrubbing
                && debounce_ready(self.last_seek_req.map(|i| i.elapsed()), SEEK_DEBOUNCE)
            {
                self.seek_to(t, SeekMode::Fast);
            } else if self.scrubbing {
                ctx.request_repaint_after(SEEK_DEBOUNCE);
            } else {
                self.pending_seek = None;
            }
        }
    }

    /// Carga inicial: sonda del video y primer fotograma.
    fn spawn(&mut self, time: Option<f64>) {
        let Some(paths) = self.paths.clone() else {
            return;
        };
        let input = self.input.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let probed = crate::media::ffmpeg::probe_video_size(&paths, &input)
                .map_err(|e| e.to_string())
                .map(|(w, h)| {
                    let a = if h > 0 {
                        w as f32 / h as f32
                    } else {
                        16.0 / 9.0
                    };
                    let d = crate::media::ffmpeg::probe_duration(&paths, &input)
                        .ok()
                        .filter(|d| d.is_finite() && *d > 0.0);
                    (a, d)
                });
            let msg = match probed {
                Err(e) => Loaded {
                    probe: None,
                    time: 0.0,
                    frame: Err(e),
                },
                Ok((a, d)) => {
                    let t = time.or(d.map(|d| d / 3.0)).unwrap_or(0.0);
                    let t = d.map_or(t, |d| t.min(d));
                    Loaded {
                        probe: Some((a, d)),
                        time: t,
                        frame: extract_frame_rgba_sized(&paths, &input, t, EDIT_W, EDIT_H)
                            .map_err(|e| e.to_string()),
                    }
                }
            };
            let _ = tx.send(msg);
        });
        self.rx = Some(rx);
    }
}

// ---------------------------------------------------------------------------
// Integración con la aplicación
// ---------------------------------------------------------------------------

impl StreamClipperApp {
    /// `true` si el formato actual usa el diseño dividido editable.
    pub(super) fn layout_editor_applies(&self) -> bool {
        self.config.output_format == OutputFormat::VerticalWebcam
    }

    pub(super) fn layout_editor_busy(&self) -> bool {
        self.layout_editor.busy()
    }

    /// Abre el editor del diseño general o del clip `i`.
    pub(super) fn open_layout_editor(&mut self, target: Target) {
        let (Some(paths), Some(input)) = (self.ffmpeg_paths.clone(), self.input.clone()) else {
            return;
        };
        let (start, clip, first_time) = match target {
            Target::Global => {
                let first = self
                    .review
                    .iter()
                    .find(|c| c.selected)
                    .map(|c| (c.suggestion.start_sec + c.suggestion.end_sec) / 2.0);
                (self.config.portrait_layout, None, first)
            }
            Target::Clip(i) => {
                let Some(c) = self.review.get(i) else {
                    return;
                };
                let (a, b) = (c.suggestion.start_sec, c.suggestion.end_sec);
                (
                    c.layout.or(self.config.portrait_layout),
                    Some((a, b)),
                    Some((a + b) / 2.0),
                )
            }
        };
        let mut ed = LayoutEditor {
            open: true,
            target,
            paths: Some(paths),
            input,
            start,
            cfg_cam: self.config.webcam_rect,
            clip,
            orig_clip: clip,
            max_clip_sec: self.config.analysis.max_clip_sec,
            // Hasta conocer la duración, la barra cubre el clip con margen.
            view_min: clip.map_or(0.0, |c| (c.0 - timeline::CLIP_MARGIN_SEC).max(0.0)),
            view_max: clip.map_or(1.0, |c| c.1 + timeline::CLIP_MARGIN_SEC),
            ..LayoutEditor::default()
        };
        ed.spawn(first_time);
        self.layout_editor = ed;
    }

    /// Ventana "Diseño vertical" (no hace nada si está cerrada).
    pub(super) fn layout_editor_window(&mut self, ctx: &egui::Context) {
        if !self.layout_editor.open {
            return;
        }
        let mut ed = std::mem::take(&mut self.layout_editor);
        ed.pump(ctx);

        let mut open = true;
        let mut action = Action::None;
        let title = match ed.target {
            Target::Global => "Diseño vertical".to_string(),
            Target::Clip(i) => format!("Diseño vertical – clip #{}", i + 1),
        };
        egui::Window::new(title)
            .id(egui::Id::unique("layout_editor_window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([940.0, 640.0])
            .min_size([640.0, 480.0])
            .show(ctx, |ui| {
                action = editor_contents(ui, &mut ed);
            });
        if !open {
            action = Action::Cancel;
        }
        match action {
            Action::None => {}
            Action::Cancel => ed.open = false,
            Action::Save => {
                let layout = ed.layout.normalized(ed.aspect());
                match ed.target {
                    Target::Global => self.set_global_layout(layout),
                    Target::Clip(i) => {
                        if let Some(c) = self.review.get_mut(i) {
                            c.layout = Some(layout);
                        }
                        self.apply_clip_times(i, &ed);
                    }
                }
                ed.open = false;
            }
            Action::ApplyAll => {
                let layout = ed.layout.normalized(ed.aspect());
                for c in &mut self.review {
                    c.layout = Some(layout);
                }
                if let Target::Clip(i) = ed.target {
                    self.apply_clip_times(i, &ed);
                }
                self.set_global_layout(layout);
                ed.open = false;
            }
        }
        if !ed.open {
            ed.shutdown();
        }
        self.layout_editor = ed;
    }

    /// Aplica al clip `i` el nuevo inicio/fin elegido con las asas.
    fn apply_clip_times(&mut self, i: usize, ed: &LayoutEditor) {
        let (Some((a, b)), Some(orig)) = (ed.clip, ed.orig_clip) else {
            return;
        };
        if (a, b) == orig || b - a < timeline::MIN_CLIP_SEC - 1e-6 {
            return;
        }
        if let Some(c) = self.review.get_mut(i) {
            c.suggestion.start_sec = a;
            c.suggestion.end_sec = b;
        }
    }

    /// Guarda el diseño global (y mantiene `webcam_rect` coherente).
    fn set_global_layout(&mut self, layout: PortraitLayout) {
        if let Some(cam) = layout.cam {
            self.config.webcam_rect = Some(cam);
        }
        self.config.portrait_layout = Some(layout);
        self.persist_config_quiet();
    }

    /// Botón "Editar diseño vertical…" del panel Exportar.
    pub(super) fn layout_editor_button(&mut self, ui: &mut egui::Ui) {
        let can = self.input.is_some() && self.ffmpeg_paths.is_some();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(can, egui::Button::new("Editar diseño vertical…"))
                .on_disabled_hover_text("Elige primero un video de entrada.")
                .clicked()
            {
                self.open_layout_editor(Target::Global);
            }
            if self.config.portrait_layout.is_some() {
                ui.weak("Diseño general guardado");
            } else {
                ui.weak("Diseño automático (a partir de la webcam marcada)");
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Dibujo
// ---------------------------------------------------------------------------

fn editor_contents(ui: &mut egui::Ui, ed: &mut LayoutEditor) -> Action {
    let mut action = Action::None;
    let Some(aspect) = ed.src_aspect else {
        ui.add_space(20.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Cargando el fotograma…");
        });
        if let Some(e) = &ed.error {
            ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
        }
        if ui.button("Cancelar").clicked() {
            action = Action::Cancel;
        }
        return action;
    };

    handle_keys(ui.ctx(), ed);

    let avail = ui.available_size();
    let main_h = (avail.y - 215.0).max(200.0);
    let preview_w = (main_h * 9.0 / 16.0).min(avail.x * 0.4);
    let preview_h = preview_w * 16.0 / 9.0;
    let left_w = (avail.x - preview_w - 24.0).max(120.0);
    let img_size = fit_size(vec2(left_w, main_h), aspect);

    ui.horizontal_top(|ui| {
        let (area, _) = ui.allocate_exact_size(img_size, egui::Sense::hover());
        source_pane(ui, ed, area, aspect);
        ui.add_space(8.0);
        let (prev, _) = ui.allocate_exact_size(vec2(preview_w, preview_h), egui::Sense::hover());
        preview_pane(ui, ed, prev, aspect);
    });

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let split = ed.layout.cam.is_some();
        if ui.selectable_label(!split, "Solo juego").clicked() {
            ed.set_split(false);
        }
        if ui.selectable_label(split, "Dividido").clicked() {
            ed.set_split(true);
        }
        ui.separator();
        if ui
            .add_enabled(split, egui::Button::new("⇅ Intercambiar"))
            .on_hover_text("Pone la webcam arriba o abajo")
            .clicked()
        {
            ed.layout.cam_on_top = !ed.layout.cam_on_top;
        }
        if ui
            .button("Restablecer")
            .on_hover_text("Vuelve al diseño automático con la webcam configurada")
            .clicked()
        {
            ed.layout = ed.default_layout(split);
        }
    });

    time_bar(ui, ed);

    if let Some(e) = &ed.error {
        ui.colored_label(egui::Color32::from_rgb(230, 80, 80), format!("✖ {e}"));
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui.button("Guardar").clicked() {
            action = Action::Save;
        }
        if matches!(ed.target, Target::Clip(_))
            && ui
                .button("Aplicar a todos los clips")
                .on_hover_text("Copia este diseño a todos los clips y al diseño general")
                .clicked()
        {
            action = Action::ApplyAll;
        }
        if ui.button("Cancelar").clicked() {
            action = Action::Cancel;
        }
    });
    action
}

/// Atajos: Espacio = play/pausa, ←/→ = ±1 s (±5 s con Mayús). Solo con la
/// ventana en primer plano y sin escribir en un campo de texto.
fn handle_keys(ctx: &egui::Context, ed: &mut LayoutEditor) {
    let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
    if !focused || ctx.text_edit_focused() {
        return;
    }
    let (space, back, fwd, back_big, fwd_big) = ctx.input_mut(|i| {
        (
            i.consume_key(Modifiers::NONE, Key::Space),
            i.consume_key(Modifiers::NONE, Key::ArrowLeft),
            i.consume_key(Modifiers::NONE, Key::ArrowRight),
            i.consume_key(Modifiers::SHIFT, Key::ArrowLeft),
            i.consume_key(Modifiers::SHIFT, Key::ArrowRight),
        )
    });
    if space {
        ed.toggle_play();
    }
    let delta = match (back, fwd, back_big, fwd_big) {
        (true, ..) => -KEY_STEP,
        (_, true, ..) => KEY_STEP,
        (_, _, true, _) => -KEY_STEP_BIG,
        (_, _, _, true) => KEY_STEP_BIG,
        _ => return,
    };
    let t = timeline::step_time(ed.time, delta, ed.view_min, ed.view_max);
    ed.jump(t);
}

/// Tiempo con signo relativo al clip (`-00:05` antes de la entrada).
fn format_rel(sec: f64) -> String {
    if sec < 0.0 {
        format!("-{}", format_time(-sec))
    } else {
        format_time(sec)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Play,
    Pause,
}

/// Botón de reproducción (verde, triángulo) o pausa (rojo, cuadrado) dibujado
/// con el `Painter`. `active` = es el estado actual (borde resaltado);
/// `enabled` = admite clic (si no, se ve apagado).
fn media_button(ui: &mut egui::Ui, kind: MediaKind, active: bool, enabled: bool) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 28.0), sense);
    let base = match kind {
        MediaKind::Play => Color32::from_rgb(0x22, 0xC5, 0x5E),
        MediaKind::Pause => Color32::from_rgb(0xEF, 0x44, 0x44),
    };
    let hovered = enabled && resp.hovered();
    let bg = if hovered {
        base.lerp_to_gamma(Color32::WHITE, 0.25)
    } else if enabled || active {
        base
    } else {
        base.gamma_multiply(0.35)
    };
    let fg = if enabled || active {
        Color32::WHITE
    } else {
        Color32::from_white_alpha(120)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, bg);
    if active {
        let stroke_col = base.lerp_to_gamma(Color32::WHITE, 0.6);
        painter.rect_stroke(
            rect,
            4.0,
            egui::Stroke::new(2.0, stroke_col),
            egui::StrokeKind::Inside,
        );
    }
    let c = rect.center();
    match kind {
        MediaKind::Play => {
            let pts = vec![
                pos2(c.x - 5.0, c.y - 8.0),
                pos2(c.x - 5.0, c.y + 8.0),
                pos2(c.x + 8.0, c.y),
            ];
            painter.add(egui::Shape::convex_polygon(pts, fg, egui::Stroke::NONE));
        }
        MediaKind::Pause => {
            painter.rect_filled(Rect::from_center_size(c, vec2(12.0, 12.0)), 1.0, fg);
        }
    }
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Botón de altavoz dibujado: con ondas (sonido) o con una cruz (silencio).
fn speaker_button(ui: &mut egui::Ui, muted: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), egui::Sense::click());
    let bg = if resp.hovered() {
        Color32::from_gray(70)
    } else {
        Color32::from_gray(50)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, bg);
    let c = rect.center();
    let fg = Color32::WHITE;
    painter.add(egui::Shape::convex_polygon(
        vec![
            pos2(c.x - 8.0, c.y - 3.0),
            pos2(c.x - 4.0, c.y - 3.0),
            pos2(c.x + 1.0, c.y - 8.0),
            pos2(c.x + 1.0, c.y + 8.0),
            pos2(c.x - 4.0, c.y + 3.0),
            pos2(c.x - 8.0, c.y + 3.0),
        ],
        fg,
        egui::Stroke::NONE,
    ));
    if muted {
        let red = egui::Stroke::new(2.0, Color32::from_rgb(0xEF, 0x44, 0x44));
        painter.line_segment(
            [pos2(c.x + 4.0, c.y - 5.0), pos2(c.x + 10.0, c.y + 5.0)],
            red,
        );
        painter.line_segment(
            [pos2(c.x + 10.0, c.y - 5.0), pos2(c.x + 4.0, c.y + 5.0)],
            red,
        );
    } else {
        let st = egui::Stroke::new(1.5, fg);
        painter.line_segment([pos2(c.x + 4.0, c.y - 3.0), pos2(c.x + 6.0, c.y)], st);
        painter.line_segment([pos2(c.x + 6.0, c.y), pos2(c.x + 4.0, c.y + 3.0)], st);
        painter.line_segment([pos2(c.x + 7.0, c.y - 6.0), pos2(c.x + 10.0, c.y)], st);
        painter.line_segment([pos2(c.x + 10.0, c.y), pos2(c.x + 7.0, c.y + 6.0)], st);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn time_bar(ui: &mut egui::Ui, ed: &mut LayoutEditor) {
    ui.horizontal(|ui| {
        let hint = "←/→ avanzan o retroceden 1 s (Mayús: 5 s).";
        let playing = ed.playing;
        let play = media_button(ui, MediaKind::Play, playing, !playing)
            .on_hover_text(format!("Reproducir (Espacio). {hint}"));
        let pause = media_button(ui, MediaKind::Pause, !playing, playing)
            .on_hover_text(format!("Pausar (Espacio). {hint}"));
        if play.clicked() || pause.clicked() {
            ed.toggle_play();
        }
        if playing {
            ui.colored_label(Color32::from_rgb(0x22, 0xC5, 0x5E), "● Reproduciendo");
        }
        let muted = sound::muted();
        if speaker_button(ui, muted)
            .on_hover_text(if muted { "Activar sonido" } else { "Silenciar" })
            .clicked()
        {
            sound::set_muted(!muted);
        }
        let mut vol = sound::volume_pct();
        ui.spacing_mut().slider_width = 70.0;
        let r = ui.add(egui::Slider::new(&mut vol, 0..=100).suffix(" %"));
        if r.changed() {
            sound::set_volume_pct(vol);
            if vol > 0 && muted {
                sound::set_muted(false);
            }
        }
        if let Some(w) = &ed.audio_warn {
            ui.weak(w.as_str());
        }
        ui.checkbox(&mut ed.repeat, "Repetir")
            .on_hover_text("Vuelve al inicio del clip al llegar al final");
        ui.separator();
        match ed.clip {
            Some((a, b)) => {
                ui.monospace(format!(
                    "VOD {} / {}   ·   Clip {} / {}",
                    format_time(ed.time),
                    format_time(ed.duration.unwrap_or(ed.view_max)),
                    format_rel(ed.time - a),
                    format_time(b - a),
                ));
            }
            None => {
                ui.monospace(format!(
                    "{} / {}",
                    format_time(ed.time),
                    format_time(ed.duration.unwrap_or(ed.view_max)),
                ));
            }
        }
        ui.separator();
        ui.label("Ir a");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut ed.goto_text)
                .desired_width(64.0)
                .hint_text("mm:ss"),
        );
        let go = ui.button("Ir").clicked();
        if go || (edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))) {
            match timeline::parse_time(&ed.goto_text) {
                Some(t) => {
                    ed.error = None;
                    ed.jump(t);
                }
                None => {
                    ed.error = Some("Tiempo no válido: usa ss, mm:ss o h:mm:ss.".into());
                }
            }
        }
        if ed.seek_id != ed.seek_shown {
            ui.spinner();
        }
    });

    let model = timeline::Model {
        view_min: ed.view_min,
        view_max: ed.view_max,
        time: ed.time,
        clip: ed.clip,
    };
    let out = timeline::timeline_bar(ui, &mut ed.bar, &model);
    if let Some(c) = out.clip {
        ed.clip = Some(c);
    }
    if let Some(t) = out.time {
        match out.phase {
            Phase::Idle => {}
            Phase::Click => ed.jump(t),
            Phase::DragStart => {
                ed.resume_after = ed.playing;
                ed.pause();
                ed.scrubbing = true;
                ed.scrub_to(t);
            }
            Phase::Drag => ed.scrub_to(t),
            Phase::DragEnd => {
                ed.scrubbing = false;
                let resume = std::mem::take(&mut ed.resume_after);
                if resume {
                    ed.play_from(t);
                } else {
                    ed.time = ed.clamp_time(t);
                    ed.seek_to(ed.time, SeekMode::Precise);
                }
            }
        }
    }
    if let Some((a, b)) = ed.clip {
        if let Some(w) = timeline::length_warning(b - a, ed.max_clip_sec) {
            ui.colored_label(egui::Color32::from_rgb(230, 170, 60), format!("⚠ {w}"));
        } else {
            ui.weak(format!(
                "Arrastra las asas de la barra para recortar el clip ({}–{}).",
                format_time(a),
                format_time(b)
            ));
        }
    }
}

/// Izquierda: fotograma con los rectángulos de juego y webcam editables.
fn source_pane(ui: &mut egui::Ui, ed: &mut LayoutEditor, area: Rect, aspect: f32) {
    let painter = ui.painter_at(area.expand(HANDLE));
    match &ed.texture {
        Some(tex) => {
            painter.image(
                tex.id(),
                area,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            painter.rect_filled(area, 0.0, Color32::from_gray(30));
        }
    }

    // Cuerpos (mover) primero y asas después: el último en registrarse gana.
    for w in [Which::Game, Which::Cam] {
        interact_rect(ui, ed, area, aspect, w, DragKind::Move);
    }
    for w in [Which::Game, Which::Cam] {
        for c in Corner::ALL {
            interact_rect(ui, ed, area, aspect, w, DragKind::Resize(c));
        }
    }

    for (w, color, name) in [(Which::Game, CYAN, "Juego"), (Which::Cam, PINK, "Webcam")] {
        let Some(r) = ed.rect_of(w) else { continue };
        let sr = norm_to_screen(r, area);
        painter.rect_filled(
            sr,
            0.0,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 22),
        );
        painter.rect_stroke(
            sr,
            0.0,
            egui::Stroke::new(2.0, color),
            egui::StrokeKind::Inside,
        );
        painter.text(
            sr.left_top() + vec2(HANDLE, 3.0),
            egui::Align2::LEFT_TOP,
            name,
            egui::FontId::proportional(12.0),
            color,
        );
        for c in Corner::ALL {
            let p = norm_to_screen(NormRect::new(c.point(r).x, c.point(r).y, 0.0, 0.0), area)
                .left_top();
            let h = Rect::from_center_size(p, Vec2::splat(HANDLE));
            painter.rect_filled(h, 1.0, color);
            painter.rect_stroke(
                h,
                1.0,
                egui::Stroke::new(1.0, Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }
    }
}

/// Registra la interacción de un cuerpo o asa y aplica el arrastre.
fn interact_rect(
    ui: &mut egui::Ui,
    ed: &mut LayoutEditor,
    area: Rect,
    aspect: f32,
    which: Which,
    kind: DragKind,
) {
    let Some(r) = ed.rect_of(which) else { return };
    let sr = norm_to_screen(r, area);
    let (rect, cursor) = match kind {
        DragKind::Move => (sr, egui::CursorIcon::Grab),
        DragKind::Resize(c) => {
            let p = norm_to_screen(NormRect::new(c.point(r).x, c.point(r).y, 0.0, 0.0), area)
                .left_top();
            (
                Rect::from_center_size(p, Vec2::splat(HANDLE * 1.6)),
                c.cursor(),
            )
        }
    };
    let id = ui.scope_id().with((
        "layout_rect",
        which as u8,
        match kind {
            DragKind::Move => 0u8,
            DragKind::Resize(c) => 1 + c as u8,
        },
    ));
    let resp = ui.interact(rect, id, egui::Sense::drag());
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(cursor);
    }
    if resp.drag_started()
        && let Some(p) = resp.interact_pointer_pos()
    {
        ed.drag = Some(Drag {
            which,
            kind,
            start: r,
            ptr: screen_to_norm_raw(p, area),
        });
    }
    if resp.dragged()
        && let (Some(d), Some(p)) = (ed.drag, resp.interact_pointer_pos())
        && d.which == which
        && d.kind == kind
    {
        let new = match kind {
            DragKind::Move => {
                let now = screen_to_norm_raw(p, area);
                move_rect(d.start, now - d.ptr)
            }
            DragKind::Resize(c) => resize_from_corner(
                d.start,
                c,
                screen_to_norm(p, area),
                ed.aspect_of(which),
                aspect,
            ),
        };
        ed.set_rect(which, new);
    }
    if resp.drag_stopped() {
        ed.drag = None;
        ed.renormalize();
    }
}

/// Derecha: vista previa 9:16 con las mismas texturas y UV, y divisor.
fn preview_pane(ui: &mut egui::Ui, ed: &mut LayoutEditor, prev: Rect, aspect: f32) {
    let (cam_slot, game_slot) = preview_slots(&ed.layout, prev);
    let painter = ui.painter_at(prev.expand(12.0));
    painter.rect_filled(prev, 0.0, Color32::BLACK);
    if let Some(tex) = &ed.texture {
        painter.image(tex.id(), game_slot, uv_of(ed.layout.game), Color32::WHITE);
        if let (Some(slot), Some(cam)) = (cam_slot, ed.layout.cam) {
            painter.image(tex.id(), slot, uv_of(cam), Color32::WHITE);
        }
    }
    painter.rect_stroke(
        game_slot,
        0.0,
        egui::Stroke::new(1.5, CYAN),
        egui::StrokeKind::Inside,
    );
    let Some(slot) = cam_slot else { return };
    painter.rect_stroke(
        slot,
        0.0,
        egui::Stroke::new(1.5, PINK),
        egui::StrokeKind::Inside,
    );

    // Divisor arrastrable.
    let y = if ed.layout.cam_on_top {
        slot.bottom()
    } else {
        slot.top()
    };
    let pill = Rect::from_center_size(pos2(prev.center().x, y), vec2(64.0, 20.0));
    let resp = ui.interact(
        pill,
        ui.scope_id().with("layout_divider"),
        egui::Sense::drag(),
    );
    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
    }
    if resp.dragged()
        && let Some(p) = resp.interact_pointer_pos()
    {
        ed.layout.cam_fraction = fraction_from_divider(p.y, prev, ed.layout.cam_on_top);
        ed.layout = ed.layout.normalized(aspect);
    }
    painter.rect_filled(pill, 10.0, Color32::WHITE);
    painter.rect_stroke(
        pill,
        10.0,
        egui::Stroke::new(1.0, Color32::from_gray(120)),
        egui::StrokeKind::Inside,
    );
    for col in 0..3 {
        for row in 0..2 {
            let c = pill.center() + vec2((col as f32 - 1.0) * 9.0, (row as f32 - 0.5) * 6.0);
            painter.circle_filled(c, 1.6, Color32::from_gray(70));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A169: f32 = 16.0 / 9.0;

    fn area() -> Rect {
        Rect::from_min_size(pos2(100.0, 50.0), vec2(800.0, 450.0))
    }

    fn inside(r: NormRect) -> bool {
        r.x >= -1e-5 && r.y >= -1e-5 && r.x + r.w <= 1.0 + 1e-4 && r.y + r.h <= 1.0 + 1e-4
    }

    fn px_aspect(r: NormRect) -> f32 {
        (r.w * A169) / r.h
    }

    #[test]
    fn screen_norm_roundtrip() {
        let a = area();
        let r = NormRect::new(0.25, 0.5, 0.5, 0.25);
        let s = norm_to_screen(r, a);
        assert_eq!(s.min, pos2(300.0, 275.0));
        assert_eq!(s.size(), vec2(400.0, 112.5));
        let n = screen_to_norm(s.min, a);
        assert!((n.x - 0.25).abs() < 1e-6 && (n.y - 0.5).abs() < 1e-6);
        // Acotado y sin acotar.
        let out = screen_to_norm(pos2(0.0, 1000.0), a);
        assert_eq!(out, pos2(0.0, 1.0));
        assert!(screen_to_norm_raw(pos2(0.0, 0.0), a).x < 0.0);
        let empty = Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 0.0));
        assert_eq!(screen_to_norm(pos2(5.0, 5.0), empty), pos2(0.0, 0.0));
    }

    #[test]
    fn move_stays_inside() {
        let r = NormRect::new(0.4, 0.4, 0.2, 0.3);
        let m = move_rect(r, vec2(0.1, -0.1));
        assert!((m.x - 0.5).abs() < 1e-6 && (m.y - 0.3).abs() < 1e-6);
        assert_eq!((m.w, m.h), (0.2, 0.3));
        let far = move_rect(r, vec2(5.0, 5.0));
        assert!(inside(far));
        assert!((far.x + far.w - 1.0).abs() < 1e-6 && (far.y + far.h - 1.0).abs() < 1e-6);
        let neg = move_rect(r, vec2(-5.0, -5.0));
        assert_eq!((neg.x, neg.y), (0.0, 0.0));
    }

    #[test]
    fn resize_keeps_aspect_and_anchor() {
        let target = 1080.0 / 576.0;
        let start = NormRect::new(0.2, 0.2, 0.3, 0.3 * A169 / target);
        for c in Corner::ALL {
            for p in [
                pos2(0.9, 0.9),
                pos2(0.1, 0.1),
                pos2(0.5, 0.05),
                pos2(0.0, 1.0),
                pos2(1.0, 0.0),
            ] {
                let r = resize_from_corner(start, c, p, target, A169);
                assert!(inside(r), "{c:?} {p:?} {r:?}");
                assert!((px_aspect(r) - target).abs() < 1e-3, "{c:?} {p:?} {r:?}");
                assert!(r.w >= MIN_RECT - 1e-6 && r.h >= MIN_RECT - 1e-6);
                let a0 = c.opposite().point(start);
                let a1 = c.opposite().point(r);
                assert!((a0.x - a1.x).abs() < 1e-5 && (a0.y - a1.y).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn resize_follows_pointer_and_has_minimum() {
        let start = NormRect::new(0.1, 0.1, 0.2, 0.2 * A169);
        // Aspecto 1:1 en píxeles: el alto normalizado = ancho * A169.
        let r = resize_from_corner(start, Corner::BottomRight, pos2(0.5, 0.9), 1.0, A169);
        assert!((r.x - 0.1).abs() < 1e-6 && (r.y - 0.1).abs() < 1e-6);
        assert!((r.w - 0.45).abs() < 1e-5); // manda el mayor de dx y dy*k
        // Arrastrar la esquina más allá de la fija encoge al mínimo.
        let tiny = resize_from_corner(start, Corner::BottomRight, pos2(0.0, 0.0), 1.0, A169);
        assert!((tiny.w - MIN_RECT).abs() < 1e-6);
        assert!((tiny.x - 0.1).abs() < 1e-6);
        // Esquina superior izquierda: la inferior derecha queda fija.
        let tl = resize_from_corner(start, Corner::TopLeft, pos2(0.0, 0.0), 1.0, A169);
        assert!((tl.x + tl.w - 0.3).abs() < 1e-5);
        assert!(inside(tl));
    }

    #[test]
    fn resize_invalid_aspect_falls_back() {
        let start = NormRect::new(0.1, 0.1, 0.2, 0.1);
        let r = resize_from_corner(start, Corner::BottomRight, pos2(0.5, 0.5), 0.0, A169);
        assert!(inside(r));
        assert!((r.w / r.h - 2.0).abs() < 1e-3);
    }

    #[test]
    fn divider_fraction_is_clamped() {
        let p = Rect::from_min_size(pos2(0.0, 0.0), vec2(270.0, 480.0));
        let f = fraction_from_divider(144.0, p, true);
        assert!((f - 0.3).abs() < 1e-6);
        let f = fraction_from_divider(480.0 - 144.0, p, false);
        assert!((f - 0.3).abs() < 1e-6);
        assert_eq!(
            fraction_from_divider(-50.0, p, true),
            PortraitLayout::MIN_CAM_FRACTION
        );
        assert_eq!(
            fraction_from_divider(900.0, p, true),
            PortraitLayout::MAX_CAM_FRACTION
        );
        let z = Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 0.0));
        assert_eq!(
            fraction_from_divider(1.0, z, true),
            PortraitLayout::DEFAULT_CAM_FRACTION
        );
    }

    #[test]
    fn preview_slots_follow_layout() {
        let p = Rect::from_min_size(pos2(10.0, 20.0), vec2(270.0, 480.0));
        let mut l = PortraitLayout::default_for(Some(NormRect::new(0.7, 0.7, 0.28, 0.26)), A169);
        let (cam, game) = preview_slots(&l, p);
        let cam = cam.unwrap_or(p);
        assert!((cam.height() - 144.0).abs() < 1.0);
        assert!((cam.bottom() - game.top()).abs() < 1e-3);
        assert_eq!(cam.top(), p.top());
        l.cam_on_top = false;
        let (cam, game) = preview_slots(&l, p);
        let cam = cam.unwrap_or(p);
        assert_eq!(cam.bottom(), p.bottom());
        assert!((game.bottom() - cam.top()).abs() < 1e-3);
        l.cam = None;
        let (cam, game) = preview_slots(&l, p);
        assert!(cam.is_none());
        assert_eq!(game, p);
    }

    #[test]
    fn fit_size_keeps_aspect() {
        let s = fit_size(vec2(1000.0, 300.0), A169);
        assert!((s.x / s.y - A169).abs() < 1e-3 && s.y <= 300.0 + 1e-3);
        let s = fit_size(vec2(300.0, 1000.0), A169);
        assert!((s.x - 300.0).abs() < 1e-3);
        let s = fit_size(vec2(300.0, 300.0), f32::NAN);
        assert!((s.x / s.y - A169).abs() < 1e-3);
    }
}
