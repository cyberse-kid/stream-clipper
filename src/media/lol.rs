//! Detección local de kills y muertes en VODs de League of Legends.
//!
//! Método (sin red, memoria acotada, un único ffmpeg en streaming):
//! * ffmpeg decodifica solo fotogramas clave (`-skip_frame nokey`, ~1 cada 2 s)
//!   y entrega por fotograma una franja del K/D/A (ampliada) y una miniatura
//!   64x36 en un único `rawvideo` de tamaño fijo.
//! * El K/D/A se lee con el OCR de Windows (`Windows.Media.Ocr`), se filtra
//!   (confirmación en lecturas seguidas, monotonía, saltos sospechosos,
//!   reinicio = nueva partida) y sus aumentos dan kills, muertes y asistencias.
//! * La saturación media de la miniatura (sin webcam ni HUD) detecta la pantalla
//!   en grises de la muerte y fija el instante exacto de las muertes.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use super::ocr::{Ocr, OcrLine};
use super::{Ctx, FfmpegPaths, MediaError, hidden_command};
use crate::models::{CandidateSegment, GameEvent, GameEventKind, NormRect};

pub type Kda = (u32, u32, u32);

/// Miniatura para la saturación.
const THUMB_W: usize = 64;
const THUMB_H: usize = 36;
/// Ampliación de la franja del K/D/A antes del OCR.
const KDA_SCALE: u32 = 4;
/// Relleno (px) alrededor de la franja para el OCR.
const OCR_PAD: u32 = 12;
/// Saturación media (0..255) por debajo de la cual el fotograma es "gris".
pub const GRAY_SAT_MAX: f32 = 4.0;
/// Una muerte baja la saturación por debajo de esta fracción de la habitual.
const DIP_RATIO: f32 = 0.6;
/// Muestras a cada lado para calcular la saturación habitual.
const DIP_WINDOW: usize = 40;
/// Duración mínima de un tramo gris para contar como muerte.
const GRAY_MIN_SEC: f64 = 4.0;
/// Separación máxima entre kills de una misma racha.
const MULTIKILL_GAP_SEC: f64 = 10.0;
/// Cambio medio de la franja (0..255) por debajo del cual se reutiliza la lectura.
const STRIP_SAME_DIFF: f32 = 2.5;
/// Se vuelve a leer aunque la franja no cambie cada N fotogramas.
const REREAD_EVERY: usize = 20;

#[derive(Debug, Clone, Default)]
pub struct LolStats {
    pub samples: usize,
    pub ocr_calls: u32,
    pub ocr_reused: u32,
    /// Lecturas sin patrón K/D/A reconocible.
    pub ocr_failed: u32,
    /// Lecturas descartadas por desacuerdo entre las dos pasadas de OCR.
    pub ocr_disagree: u32,
    pub sat_min: f32,
    pub sat_median: f32,
}

#[derive(Debug, Clone, Default)]
pub struct LolReport {
    /// Zona del K/D/A usada; `None` si no se encontró (no es LoL o HUD oculto).
    pub kda_rect: Option<NormRect>,
    pub games: u32,
    pub events: Vec<GameEvent>,
    pub keyframe_interval: f64,
    pub gray_segments: Vec<(f64, f64)>,
    /// Instante de inicio de cada partida detectada.
    pub game_starts: Vec<f64>,
    pub stats: LolStats,
    /// Serie (tiempo, saturación, lectura) para diagnóstico.
    pub series: Vec<(f64, f32, Option<Kda>)>,
}

// ---------------------------------------------------------------------------
// Lectura del K/D/A (texto OCR -> valores)
// ---------------------------------------------------------------------------

fn map_char(c: char) -> char {
    match c {
        '0'..='9' | '/' => c,
        '\\' | '⁄' | '∕' => '/',
        'O' | 'o' | 'Q' | 'D' => '0',
        'l' | 'I' | 'i' | '|' | '!' => '1',
        'S' => '5',
        'B' => '8',
        'Z' => '2',
        _ => ' ',
    }
}

/// Busca `K/D/A` en un texto OCR tolerando errores típicos (O↔0, l/I↔1,
/// espacios alrededor de las barras).
pub fn parse_kda(text: &str) -> Option<Kda> {
    let mut s: String = text.chars().map(map_char).collect();
    while s.contains(" /") || s.contains("/ ") {
        s = s.replace(" /", "/").replace("/ ", "/");
    }
    s.split_whitespace().find_map(|tok| {
        let mut it = tok.split('/');
        let a = it.next()?;
        let b = it.next()?;
        let c = it.next()?;
        if it.next().is_some() {
            return None;
        }
        let num = |t: &str| {
            (!t.is_empty() && t.len() <= 3 && t.bytes().all(|b| b.is_ascii_digit()))
                .then(|| t.parse::<u32>().ok())
                .flatten()
        };
        Some((num(a)?, num(b)?, num(c)?))
    })
}

fn lines_text(lines: &[OcrLine]) -> String {
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Caja (x0, y0, x1, y1) de las palabras de una línea que forman un K/D/A.
fn kda_bbox(lines: &[OcrLine]) -> Option<(f32, f32, f32, f32)> {
    for line in lines {
        // Palabras candidatas: contienen dígitos o barras; se prueba cada ventana contigua.
        let words = &line.words;
        for i in 0..words.len() {
            let mut text = String::new();
            for j in i..words.len().min(i + 5) {
                text.push_str(&words[j].text);
                text.push(' ');
                // Solo vale si la ventana entera es K/D/A y la anterior no lo era ya.
                let mapped: String = text.chars().map(map_char).collect();
                if mapped
                    .chars()
                    .any(|c| c != ' ' && c != '/' && !c.is_ascii_digit())
                {
                    break;
                }
                if parse_kda(&text).is_some() {
                    let ws = &words[i..=j];
                    let x0 = ws.iter().map(|w| w.x).fold(f32::MAX, f32::min);
                    let y0 = ws.iter().map(|w| w.y).fold(f32::MAX, f32::min);
                    let x1 = ws.iter().map(|w| w.x + w.w).fold(0.0, f32::max);
                    let y1 = ws.iter().map(|w| w.y + w.h).fold(0.0, f32::max);
                    return Some((x0, y0, x1, y1));
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Seguimiento del K/D/A y generación de eventos
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Raw {
    NewGame,
    Kill { jump: bool },
    Death,
    Assist,
}

#[derive(Debug, Clone, Copy)]
struct RawEvent {
    idx: usize,
    raw: Raw,
    after: Kda,
}

#[derive(Default)]
struct Tracker {
    cur: Option<Kda>,
    pending: Option<(Kda, usize, u32)>,
    games: u32,
    raws: Vec<RawEvent>,
}

impl Tracker {
    fn current(&self) -> Option<Kda> {
        self.cur
    }

    fn new_game(&mut self, r: Kda, first: usize) {
        self.cur = Some(r);
        self.games += 1;
        self.raws.push(RawEvent {
            idx: first,
            raw: Raw::NewGame,
            after: r,
        });
    }

    fn feed(&mut self, idx: usize, reading: Option<Kda>) {
        let Some(r) = reading else {
            return;
        };
        let Some(c) = self.cur else {
            self.confirm(r, idx, 2, |t, first| t.new_game(r, first));
            return;
        };
        if r == c {
            self.pending = None;
            return;
        }
        let decreased = r.0 < c.0 || r.1 < c.1 || r.2 < c.2;
        if decreased {
            // Reinicio a 0/0/0 = nueva partida; cualquier otro descenso exige más pruebas.
            let need = if r == (0, 0, 0) { 2 } else { 3 };
            self.confirm(r, idx, need, |t, first| t.new_game(r, first));
            return;
        }
        let (dk, dd, da) = (r.0 - c.0, r.1 - c.1, r.2 - c.2);
        if dk > 5 || dd > 5 || da > 12 {
            // Salto absurdo: solo se acepta si se mantiene mucho tiempo, sin eventos.
            self.confirm(r, idx, 4, |t, _| t.cur = Some(r));
            return;
        }
        let jump = dk + dd + da > 2;
        let need = if jump { 3 } else { 2 };
        self.confirm(r, idx, need, |t, first| {
            let mut push = |raw: Raw, n: u32| {
                for _ in 0..n {
                    t.raws.push(RawEvent {
                        idx: first,
                        raw,
                        after: r,
                    });
                }
            };
            push(Raw::Kill { jump }, dk);
            push(Raw::Death, dd);
            push(Raw::Assist, da);
            t.cur = Some(r);
        });
    }

    /// Cuenta lecturas seguidas del mismo valor; al llegar a `need` ejecuta `accept`.
    fn confirm(&mut self, r: Kda, idx: usize, need: u32, accept: impl FnOnce(&mut Self, usize)) {
        let (first, count) = match self.pending {
            Some((p, first, n)) if p == r => (first, n + 1),
            // Un valor mayor que el pendiente es el mismo cambio en curso (p. ej.
            // muerte y kill con 2 s de diferencia): se conserva el primer instante.
            Some((p, first, n))
                if r.0 >= p.0
                    && r.1 >= p.1
                    && r.2 >= p.2
                    && self
                        .cur
                        .is_some_and(|c| r.0 >= c.0 && r.1 >= c.1 && r.2 >= c.2) =>
            {
                (first, n + 1)
            }
            _ => (idx, 1),
        };
        if count >= need {
            self.pending = None;
            accept(self, first);
        } else {
            self.pending = Some((r, first, count));
        }
    }
}

/// Mediana de la saturación en una ventana centrada (referencia "color normal").
fn local_median(sat: &[f32], i: usize) -> f32 {
    let lo = i.saturating_sub(DIP_WINDOW);
    let hi = (i + DIP_WINDOW + 1).min(sat.len());
    let mut v: Vec<f32> = sat[lo..hi].to_vec();
    v.sort_by(f32::total_cmp);
    v[v.len() / 2]
}

/// Tramos de pantalla en grises (muerte): saturación claramente por debajo de la
/// habitual de su entorno (o casi nula), sostenida. Devuelve (primera, última) muestra.
fn gray_runs(sat: &[f32], times: &[f64], interval: f64) -> Vec<(usize, usize)> {
    let t = |i: usize| times.get(i).copied().unwrap_or(i as f64 * interval);
    let dip: Vec<bool> = (0..sat.len())
        .map(|i| sat[i] < GRAY_SAT_MAX || sat[i] < DIP_RATIO * local_median(sat, i))
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < sat.len() {
        if dip[i] {
            let s = i;
            while i + 1 < sat.len() && dip[i + 1] {
                i += 1;
            }
            if t(i) - t(s) + interval >= GRAY_MIN_SEC {
                out.push((s, i));
            }
        }
        i += 1;
    }
    out
}

/// Convierte lo seguido en eventos con tiempo.
fn build_events(raws: &[RawEvent], sat: &[f32], times: &[f64], interval: f64) -> Vec<GameEvent> {
    let t = |i: usize| times.get(i).copied().unwrap_or(i as f64 * interval);
    let grays = gray_runs(sat, times, interval);
    let mut events = Vec::new();
    // Racha de kills en curso: (inicio, fin, cuenta, K/D/A, confianza).
    type Chain = Option<(f64, f64, u8, Kda, f32)>;
    let flush = |chain: &mut Chain, events: &mut Vec<GameEvent>| {
        if let Some((s, e, n, after, conf)) = chain.take() {
            events.push(GameEvent {
                time_sec: e,
                start_sec: s,
                kind: if n == 1 {
                    GameEventKind::Kill
                } else {
                    GameEventKind::MultiKill(n)
                },
                kda_after: after,
                confidence: conf,
            });
        }
    };
    let mut chain: Chain = None;
    for ev in raws {
        let time = t(ev.idx);
        match ev.raw {
            Raw::NewGame => flush(&mut chain, &mut events),
            Raw::Kill { jump } => {
                let conf = if jump { 0.7 } else { 0.9 };
                match &mut chain {
                    Some((_, end, n, after, c))
                        if time - *end <= MULTIKILL_GAP_SEC + interval * 0.5 =>
                    {
                        *end = time;
                        *n = n.saturating_add(1).min(5);
                        *after = ev.after;
                        *c = c.min(conf);
                    }
                    _ => {
                        flush(&mut chain, &mut events);
                        chain = Some((time, time, 1, ev.after, conf));
                    }
                }
            }
            Raw::Death => {
                flush(&mut chain, &mut events);
                // El gris que empieza cerca del aumento de D marca el instante exacto.
                let gray = grays
                    .iter()
                    .map(|&(s, _)| t(s))
                    .find(|&gs| gs >= time - 8.0 && gs <= time + 4.0);
                let (when, conf) = match gray {
                    Some(gs) => (gs.min(time), 0.95),
                    None => (time, 0.7),
                };
                events.push(GameEvent {
                    time_sec: when,
                    start_sec: when,
                    kind: GameEventKind::Death,
                    kda_after: ev.after,
                    confidence: conf,
                });
            }
            Raw::Assist => events.push(GameEvent {
                time_sec: time,
                start_sec: time,
                kind: GameEventKind::Assist,
                kda_after: ev.after,
                confidence: 0.8,
            }),
        }
    }
    flush(&mut chain, &mut events);
    events.sort_by(|a, b| a.time_sec.total_cmp(&b.time_sec));
    events
}

// ---------------------------------------------------------------------------
// Imagen
// ---------------------------------------------------------------------------

fn luma(rgb: &[u8]) -> Vec<u8> {
    rgb.as_chunks::<3>()
        .0
        .iter()
        .map(|p| {
            ((u32::from(p[0]) * 299 + u32::from(p[1]) * 587 + u32::from(p[2]) * 114) / 1000) as u8
        })
        .collect()
}

/// Estira el contraste, opcionalmente invierte y añade un marco; devuelve (ancho, alto, píxeles).
fn prepare_ocr_image(gray: &[u8], w: u32, h: u32, invert: bool) -> (u32, u32, Vec<u8>) {
    let (lo, hi) = gray
        .iter()
        .fold((255u8, 0u8), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    let range = u32::from(hi.saturating_sub(lo)).max(1);
    let (nw, nh) = (w + 2 * OCR_PAD, h + 2 * OCR_PAD);
    let bg = if invert { 255 } else { 0 };
    let mut out = vec![bg; (nw * nh) as usize];
    for y in 0..h {
        for x in 0..w {
            let v = gray[(y * w + x) as usize];
            let s = (u32::from(v.saturating_sub(lo)) * 255 / range) as u8;
            let p = if invert { 255 - s } else { s };
            out[((y + OCR_PAD) * nw + x + OCR_PAD) as usize] = p;
        }
    }
    (nw, nh, out)
}

fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 255.0;
    }
    let s: u64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    s as f32 / a.len() as f32
}

/// Saturación media (0..255) de la miniatura, sin webcam ni HUD.
fn thumb_saturation(rgb: &[u8], row_stride: usize, webcam: Option<NormRect>) -> f32 {
    let (mut sum, mut n) = (0u64, 0u64);
    for y in 0..THUMB_H {
        let fy = (y as f32 + 0.5) / THUMB_H as f32;
        // Se descartan el HUD superior e inferior.
        if !(0.10..0.80).contains(&fy) {
            continue;
        }
        for x in 0..THUMB_W {
            let fx = (x as f32 + 0.5) / THUMB_W as f32;
            if fx < 0.20 && fy < 0.22 {
                continue;
            }
            if let Some(c) = webcam
                && fx >= c.x - 0.02
                && fx <= c.x + c.w + 0.02
                && fy >= c.y - 0.02
                && fy <= c.y + c.h + 0.02
            {
                continue;
            }
            let o = y * row_stride + x * 3;
            let p = &rgb[o..o + 3];
            let mx = p[0].max(p[1]).max(p[2]);
            let mn = p[0].min(p[1]).min(p[2]);
            sum += u64::from(mx - mn);
            n += 1;
        }
    }
    if n == 0 { 255.0 } else { sum as f32 / n as f32 }
}

// ---------------------------------------------------------------------------
// ffmpeg
// ---------------------------------------------------------------------------

fn io_spawn(source: std::io::Error) -> MediaError {
    MediaError::Spawn {
        tool: "ffmpeg",
        source,
    }
}

/// Intervalo mediano entre fotogramas clave (ffprobe sobre los primeros 2 min).
pub fn probe_keyframe_interval(paths: &FfmpegPaths, input: &Path) -> Option<f64> {
    let out = hidden_command(&paths.ffprobe)
        .args(["-hide_banner", "-v", "error", "-skip_frame", "nokey"])
        .args(["-select_streams", "v:0", "-show_entries", "frame=pts_time"])
        .args(["-of", "csv=p=0", "-read_intervals", "%+120"])
        .arg(input)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let times: Vec<f64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
        .collect();
    median_interval(&times)
}

fn median_interval(times: &[f64]) -> Option<f64> {
    let mut d: Vec<f64> = times
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|d| *d > 0.0)
        .collect();
    if d.is_empty() {
        return None;
    }
    d.sort_by(f64::total_cmp);
    Some(d[d.len() / 2])
}

/// Franja superior derecha (en píxeles de origen) donde se busca el K/D/A.
fn search_strip(w: u32, h: u32) -> (u32, u32, u32, u32) {
    let x = (w as f32 * 0.55) as u32 & !1;
    let sh = ((h as f32 * 0.08) as u32 + 1) & !1;
    (x, 0, (w - x) & !1, sh)
}

/// Un fotograma de la franja de búsqueda ampliada ×3 en grises.
fn grab_search_strip(
    paths: &FfmpegPaths,
    input: &Path,
    t: f64,
    (sx, sy, sw, sh): (u32, u32, u32, u32),
) -> Option<Vec<u8>> {
    let out = hidden_command(&paths.ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-ss"])
        .arg(format!("{t:.2}"))
        .arg("-i")
        .arg(input)
        .args(["-frames:v", "1", "-an", "-vf"])
        .arg(format!(
            "crop={sw}:{sh}:{sx}:{sy},scale={}:{}:flags=bicubic,format=gray",
            sw * 3,
            sh * 3
        ))
        .args(["-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    (out.status.success() && out.stdout.len() == (sw * 3 * sh * 3) as usize).then_some(out.stdout)
}

type BBox = (f32, f32, f32, f32);

/// Localiza el K/D/A del HUD buscando el patrón por OCR en varios instantes.
fn locate_kda(
    paths: &FfmpegPaths,
    input: &Path,
    duration: f64,
    (w, h): (u32, u32),
    ocr: &Ocr,
    ctx: &mut Ctx,
) -> Result<Option<NormRect>, MediaError> {
    let strip = search_strip(w, h);
    let (sx, _, sw, sh) = strip;
    let mut hits: Vec<BBox> = Vec::new();
    let mut t = 30.0;
    let limit = (duration - 5.0).min(3600.0);
    let mut tries = 0;
    while t < limit && tries < 45 && hits.len() < 4 {
        if ctx.is_cancelled() {
            return Err(MediaError::Cancelled);
        }
        tries += 1;
        if let Some(gray) = grab_search_strip(paths, input, t, strip) {
            for invert in [true, false] {
                let (iw, ih, img) = prepare_ocr_image(&gray, sw * 3, sh * 3, invert);
                let Ok(lines) = ocr.recognize_gray(iw, ih, &img) else {
                    continue;
                };
                if let Some((x0, y0, x1, y1)) = kda_bbox(&lines) {
                    let p = OCR_PAD as f32;
                    hits.push((
                        sx as f32 + (x0 - p) / 3.0,
                        (y0 - p) / 3.0,
                        sx as f32 + (x1 - p) / 3.0,
                        (y1 - p) / 3.0,
                    ));
                    break;
                }
            }
        }
        t += 45.0;
    }
    if hits.len() < 2 {
        return Ok(None);
    }
    // Mediana por borde: robusta frente a una caja anómala.
    let med = |f: fn(&BBox) -> f32| {
        let mut v: Vec<f32> = hits.iter().map(f).collect();
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    };
    let (x0, y0, x1, y1) = (med(|b| b.0), med(|b| b.1), med(|b| b.2), med(|b| b.3));
    // Margen: el K/D/A crece con cifras de dos dígitos.
    // `NormRect::clamped` exige al menos un 2 % de alto.
    let mh = ((y1 - y0) * 0.25).max((h as f32 * 0.026 - (y1 - y0)) / 2.0);
    let mw = (x1 - x0) * 0.20 + 4.0;
    let r = NormRect::new(
        (x0 - mw).max(0.0) / w as f32,
        (y0 - mh).max(0.0) / h as f32,
        (x1 - x0 + 2.0 * mw) / w as f32,
        (y1 - y0 + 2.0 * mh) / h as f32,
    );
    Ok(r.clamped())
}

/// Recoge los instantes (`pts_time`) que ffmpeg imprime con `showinfo`.
fn spawn_showinfo_reader(
    stderr: std::process::ChildStderr,
    times: Arc<Mutex<Vec<f64>>>,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(pos) = line.find("pts_time:") {
                let v: String = line[pos + 9..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                    .collect();
                if let (Ok(t), Ok(mut g)) = (v.parse::<f64>(), times.lock()) {
                    g.push(t);
                }
            } else if !line.contains("showinfo") {
                tail.push(line);
                if tail.len() > 12 {
                    tail.remove(0);
                }
            }
        }
        tail.join("\n")
    })
}

/// Lector OCR de la franja: si la lectura difiere del valor estable actual se
/// confirma con una segunda pasada con otro preprocesado.
struct Reader<'a> {
    ocr: &'a Ocr,
    stats: LolStats,
}

impl Reader<'_> {
    fn read(&mut self, gray: &[u8], w: u32, h: u32, invert: bool) -> Option<Kda> {
        let (iw, ih, img) = prepare_ocr_image(gray, w, h, invert);
        self.stats.ocr_calls += 1;
        let lines = self.ocr.recognize_gray(iw, ih, &img).ok()?;
        parse_kda(&lines_text(&lines))
    }

    fn read_verified(&mut self, gray: &[u8], w: u32, h: u32, expected: Option<Kda>) -> Option<Kda> {
        let Some(v) = self.read(gray, w, h, true) else {
            // Segunda oportunidad con el preprocesado contrario.
            let alt = self.read(gray, w, h, false);
            if alt.is_none() {
                self.stats.ocr_failed += 1;
            }
            return alt.filter(|a| Some(*a) == expected);
        };
        if Some(v) == expected {
            return Some(v);
        }
        match self.read(gray, w, h, false) {
            Some(alt) if alt != v => {
                self.stats.ocr_disagree += 1;
                None
            }
            _ => Some(v),
        }
    }
}

/// Detecta kills, muertes y asistencias de un VOD de LoL.
pub fn detect(
    paths: &FfmpegPaths,
    input: &Path,
    duration: f64,
    webcam: Option<NormRect>,
    kda_override: Option<NormRect>,
    ctx: &mut Ctx,
) -> Result<LolReport, MediaError> {
    let mut report = LolReport::default();
    let ocr = Ocr::new().map_err(MediaError::InvalidMedia)?;
    let (w, h) = super::ffmpeg::probe_video_size(paths, input)?;
    let interval = probe_keyframe_interval(paths, input).unwrap_or(2.0);
    report.keyframe_interval = interval;

    let rect = match kda_override.and_then(NormRect::clamped) {
        Some(r) => Some(r),
        None => locate_kda(paths, input, duration, (w, h), &ocr, ctx)?,
    };
    let Some(rect) = rect else {
        return Ok(report);
    };
    report.kda_rect = Some(rect);

    // Geometría de la franja (píxeles pares y tamaño mínimo razonable).
    let cw = (((rect.w * w as f32) as u32).max(48) + 1) & !1;
    let ch = (((rect.h * h as f32) as u32).max(16) + 1) & !1;
    let cx = ((rect.x * w as f32) as u32).min(w.saturating_sub(cw)) & !1;
    let cy = ((rect.y * h as f32) as u32).min(h.saturating_sub(ch)) & !1;
    let (kw, kh) = (cw * KDA_SCALE, ch * KDA_SCALE);
    // Con pocos fotogramas clave se decodifica todo y se muestrea 1 cada 2 s.
    let sparse = interval > 3.0;
    let sampler = if sparse { "fps=0.5," } else { "" };
    let skip: &[&str] = if sparse {
        &[]
    } else {
        &["-skip_frame", "nokey"]
    };
    let graph = format!(
        "{sampler}showinfo,split=2[a][b];[a]crop={cw}:{ch}:{cx}:{cy},scale={kw}:{kh}:flags=bicubic[k];\
         [b]scale={THUMB_W}:{THUMB_H}:flags=area,pad={kw}:{THUMB_H}:0:0[s];[k][s]vstack,format=rgb24"
    );
    let row = kw as usize * 3;
    let frame_len = row * (kh as usize + THUMB_H);

    let mut child = hidden_command(&paths.ffmpeg)
        .args(["-hide_banner", "-nostdin", "-nostats", "-v", "info"])
        .args(skip)
        .arg("-i")
        .arg(input)
        .args(["-an", "-sn", "-vf", &graph])
        .args(["-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io_spawn)?;
    let times = Arc::new(Mutex::new(Vec::<f64>::new()));
    let stderr_h = child
        .stderr
        .take()
        .map(|e| spawn_showinfo_reader(e, Arc::clone(&times)));
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(MediaError::InvalidMedia("ffmpeg sin salida".into()));
    };

    let mut reader = Reader {
        ocr: &ocr,
        stats: LolStats::default(),
    };
    let mut tracker = Tracker::default();
    let mut sats: Vec<f32> = Vec::new();
    let mut readings: Vec<Option<Kda>> = Vec::new();
    let mut buf = vec![0u8; frame_len];
    let mut prev_strip: Vec<u8> = Vec::new();
    let mut last_reading: Option<Kda> = None;
    let mut since_read = 0usize;
    let mut idx = 0usize;
    loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(MediaError::Cancelled);
        }
        if stdout.read_exact(&mut buf).is_err() {
            break;
        }
        let strip = luma(&buf[..row * kh as usize]);
        let thumb = &buf[row * kh as usize..];
        sats.push(thumb_saturation(thumb, row, webcam));

        let same = !prev_strip.is_empty()
            && since_read < REREAD_EVERY
            && mean_abs_diff(&strip, &prev_strip) < STRIP_SAME_DIFF;
        let reading = if same {
            reader.stats.ocr_reused += 1;
            since_read += 1;
            last_reading
        } else {
            since_read = 0;
            let r = reader.read_verified(&strip, kw, kh, tracker.current());
            prev_strip = strip;
            last_reading = r;
            r
        };
        readings.push(reading);
        tracker.feed(idx, reading);
        idx += 1;

        if idx.is_multiple_of(25) {
            let t = times.lock().ok().and_then(|g| g.last().copied());
            let t = t.unwrap_or(idx as f64 * interval);
            (ctx.progress)((t / duration.max(1.0)) as f32);
        }
    }
    drop(stdout);
    let status = child.wait().map_err(io_spawn)?;
    let tail = super::join_stderr(stderr_h);
    if idx == 0 && !status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffmpeg",
            code: status.code(),
            stderr: tail,
        });
    }
    (ctx.progress)(1.0);

    let times = times.lock().map(|g| g.clone()).unwrap_or_default();
    if let Some(m) = median_interval(&times) {
        report.keyframe_interval = m;
    }
    let step = report.keyframe_interval;
    let t_of = |i: usize| times.get(i).copied().unwrap_or(i as f64 * step);
    report.games = tracker.games;
    report.game_starts = tracker
        .raws
        .iter()
        .filter(|r| r.raw == Raw::NewGame)
        .map(|r| t_of(r.idx))
        .collect();
    report.events = build_events(&tracker.raws, &sats, &times, step);
    report.gray_segments = gray_runs(&sats, &times, step)
        .into_iter()
        .map(|(s, e)| (t_of(s), t_of(e)))
        .collect();
    report.series = sats
        .iter()
        .zip(&readings)
        .enumerate()
        .map(|(i, (s, r))| (t_of(i), *s, *r))
        .collect();
    let mut sorted = sats.clone();
    sorted.sort_by(f32::total_cmp);
    reader.stats.samples = sats.len();
    reader.stats.sat_min = sorted.first().copied().unwrap_or(0.0);
    reader.stats.sat_median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    report.stats = reader.stats;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Eventos -> candidatos
// ---------------------------------------------------------------------------

/// Descripción corta de un evento ("Triple kill (7/2/3)").
pub fn describe(e: &GameEvent) -> String {
    let (k, d, a) = e.kda_after;
    format!("{} ({k}/{d}/{a})", e.kind.label())
}

/// Prioridad de un evento para el score: multikill > kill > muerte.
fn event_score(kind: GameEventKind) -> f32 {
    match kind {
        GameEventKind::MultiKill(n) => 1000.0 + 10.0 * f32::from(n),
        GameEventKind::Kill => 500.0,
        GameEventKind::Death => 200.0,
        GameEventKind::Assist => 0.0,
    }
}

/// Ventana del clip de un evento: kills [t-15, t+5]; multikill [primera-12,
/// última+6]; muerte [t-20, t+3].
fn event_window(e: &GameEvent) -> (f64, f64) {
    match e.kind {
        GameEventKind::Kill => (e.time_sec - 15.0, e.time_sec + 5.0),
        GameEventKind::MultiKill(_) => (e.start_sec - 12.0, e.time_sec + 6.0),
        GameEventKind::Death => (e.time_sec - 20.0, e.time_sec + 3.0),
        GameEventKind::Assist => (e.time_sec - 10.0, e.time_sec + 3.0),
    }
}

/// Convierte los eventos en candidatos y los fusiona con los de audio que se
/// solapen (el combinado conserva las métricas de audio y añade `event`).
/// Las asistencias no generan candidato. Devuelve la lista completa ordenada
/// por score y con ids 1..n.
pub fn merge_events_into_candidates(
    events: &[GameEvent],
    audio: Vec<CandidateSegment>,
    duration: f64,
    max_clip_sec: f64,
) -> Vec<CandidateSegment> {
    struct Group {
        start: f64,
        end: f64,
        score: f32,
        labels: Vec<String>,
    }
    let mut evs: Vec<&GameEvent> = events
        .iter()
        .filter(|e| e.kind != GameEventKind::Assist)
        .collect();
    evs.sort_by(|a, b| event_window(a).0.total_cmp(&event_window(b).0));
    let mut groups: Vec<Group> = Vec::new();
    for e in evs {
        let (s, en) = event_window(e);
        let (s, en) = (s.max(0.0), en.min(duration.max(1.0)));
        if en <= s {
            continue;
        }
        match groups.last_mut() {
            Some(g) if s <= g.end && en - g.start <= max_clip_sec => {
                g.end = g.end.max(en);
                g.score = g.score.max(event_score(e.kind));
                g.labels.push(describe(e));
            }
            _ => groups.push(Group {
                start: s,
                end: en,
                score: event_score(e.kind),
                labels: vec![describe(e)],
            }),
        }
    }

    let mut audio = audio;
    let mut out: Vec<CandidateSegment> = Vec::new();
    for g in groups {
        let (mut start, mut end) = (g.start, g.end);
        let mut cand = CandidateSegment {
            id: 0,
            start_sec: start,
            end_sec: end,
            duration_sec: 0.0,
            peak_db: 0.0,
            mean_db: 0.0,
            baseline_db: 0.0,
            score: g.score,
            transcript: None,
            event: Some(g.labels.join(" · ")),
        };
        let mut best_audio = 0.0f32;
        let mut i = 0;
        while i < audio.len() {
            let a = &audio[i];
            if a.start_sec < g.end && a.end_sec > g.start {
                let a = audio.remove(i);
                if a.end_sec.max(end) - a.start_sec.min(start) <= max_clip_sec {
                    start = start.min(a.start_sec);
                    end = end.max(a.end_sec);
                }
                if a.score > best_audio {
                    best_audio = a.score;
                    cand.peak_db = a.peak_db;
                    cand.mean_db = a.mean_db;
                    cand.baseline_db = a.baseline_db;
                }
            } else {
                i += 1;
            }
        }
        cand.start_sec = start;
        cand.end_sec = end;
        cand.duration_sec = ((end - start) * 10.0).round() / 10.0;
        // El audio solo desempata dentro de la misma clase de evento.
        cand.score += best_audio.clamp(0.0, 99.0) * 0.01;
        out.push(cand);
    }
    out.extend(audio);
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    for (i, c) in out.iter_mut().enumerate() {
        c.id = (i + 1) as u32;
    }
    out
}

/// Resumen para el registro: "Partidas: N · Kills: X (multikills: ...) · Muertes: Y".
pub fn summary_line(report: &LolReport) -> String {
    let mut kills = 0u32;
    let mut deaths = 0u32;
    let mut multi: Vec<String> = Vec::new();
    for e in &report.events {
        match e.kind {
            GameEventKind::Kill => kills += 1,
            GameEventKind::MultiKill(n) => {
                kills += u32::from(n);
                multi.push(e.kind.label().to_lowercase());
            }
            GameEventKind::Death => deaths += 1,
            GameEventKind::Assist => {}
        }
    }
    let multi = if multi.is_empty() {
        "ninguno".to_string()
    } else {
        multi.join(", ")
    };
    format!(
        "Partidas: {} · Kills: {kills} (multikills: {multi}) · Muertes: {deaths}",
        report.games
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kda_variants() {
        assert_eq!(parse_kda("5/2/0"), Some((5, 2, 0)));
        assert_eq!(parse_kda("5 / 2 / 0"), Some((5, 2, 0)));
        assert_eq!(parse_kda("S/2/O 56"), Some((5, 2, 0)));
        assert_eq!(parse_kda("10/l2/3"), Some((10, 12, 3)));
        assert_eq!(parse_kda("9 vs 7"), None);
        assert_eq!(parse_kda("5/2"), None);
        assert_eq!(parse_kda("1/2/3/4"), None);
    }

    fn events_of(raws: &[(usize, Raw, Kda)], sat: &[f32]) -> Vec<(f64, GameEventKind)> {
        let raws: Vec<RawEvent> = raws
            .iter()
            .map(|&(idx, raw, after)| RawEvent { idx, raw, after })
            .collect();
        let times: Vec<f64> = (0..sat.len()).map(|i| i as f64 * 2.0).collect();
        build_events(&raws, sat, &times, 2.0)
            .into_iter()
            .map(|e| (e.time_sec, e.kind))
            .collect()
    }

    #[test]
    fn tracker_filters_noise_and_detects_games() {
        let mut t = Tracker::default();
        let seq = [
            Some((0, 0, 0)),
            Some((0, 0, 0)),
            Some((0, 0, 0)),
            Some((8, 0, 0)), // lectura ruidosa aislada
            Some((0, 0, 0)),
            Some((1, 0, 0)),
            None,
            Some((1, 0, 0)),
            Some((1, 1, 0)),
            Some((1, 1, 0)),
            Some((0, 0, 0)),
            Some((0, 0, 0)),
        ];
        for (i, r) in seq.iter().enumerate() {
            t.feed(i, *r);
        }
        assert_eq!(t.games, 2);
        let kinds: Vec<Raw> = t.raws.iter().map(|r| r.raw).collect();
        assert_eq!(
            kinds,
            vec![
                Raw::NewGame,
                Raw::Kill { jump: false },
                Raw::Death,
                Raw::NewGame
            ]
        );
        assert_eq!(t.raws[1].idx, 5);
    }

    #[test]
    fn groups_multikills_and_matches_gray() {
        let k = Raw::Kill { jump: false };
        // Tres kills en 6 s + una kill suelta + una muerte con gris desde el índice 20.
        let mut sat = vec![30.0; 30];
        for s in &mut sat[20..24] {
            *s = 0.5;
        }
        let out = events_of(
            &[
                (3, k, (1, 0, 0)),
                (4, k, (2, 0, 0)),
                (6, k, (3, 0, 0)),
                (12, k, (4, 0, 0)),
                (21, Raw::Death, (4, 1, 0)),
            ],
            &sat,
        );
        assert_eq!(
            out,
            vec![
                (12.0, GameEventKind::MultiKill(3)),
                (24.0, GameEventKind::Kill),
                (40.0, GameEventKind::Death),
            ]
        );
    }

    #[test]
    fn events_merge_with_audio_candidates() {
        let cand = |id, s: f64, e: f64, score| CandidateSegment {
            id,
            start_sec: s,
            end_sec: e,
            duration_sec: e - s,
            peak_db: 10.0,
            mean_db: 5.0,
            baseline_db: 1.0,
            score,
            transcript: None,
            event: None,
        };
        let ev = |t: f64, kind| GameEvent {
            time_sec: t,
            start_sec: t,
            kind,
            kda_after: (7, 2, 3),
            confidence: 0.9,
        };
        let events = [
            GameEvent {
                start_sec: 1058.0,
                ..ev(1066.0, GameEventKind::MultiKill(3))
            },
            ev(2000.0, GameEventKind::Death),
            ev(3000.0, GameEventKind::Assist),
        ];
        let audio = vec![cand(1, 1050.0, 1075.0, 30.0), cand(2, 5000.0, 5020.0, 40.0)];
        let out = merge_events_into_candidates(&events, audio, 7000.0, 60.0);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].event.as_deref(), Some("Triple kill (7/2/3)"));
        assert!((out[0].start_sec - 1046.0).abs() < 1e-9);
        assert!((out[0].end_sec - 1075.0).abs() < 1e-9);
        assert_eq!(out[0].peak_db, 10.0);
        assert_eq!(out[1].event.as_deref(), Some("Muerte (7/2/3)"));
        assert_eq!(out[2].event, None);
        assert_eq!(out.iter().map(|c| c.id).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    fn fmt_t(t: f64) -> String {
        let s = t.max(0.0) as u64;
        format!("{:02}:{:02}", s / 60, s % 60)
    }

    /// Diagnóstico sobre un VOD real:
    /// `SC_LOL_VIDEO=ruta cargo test --release diagnose_lol -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn diagnose_lol() {
        let Some(video) = std::env::var_os("SC_LOL_VIDEO") else {
            println!("Define SC_LOL_VIDEO");
            return;
        };
        let video = std::path::PathBuf::from(video);
        let paths = crate::media::ffmpeg::resolve(None).expect("ffmpeg");
        let duration = crate::media::ffmpeg::probe_duration(&paths, &video).expect("duración");
        let webcam = Some(NormRect::new(0.728125, 0.7416667, 0.27031255, 0.25833333));
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let t0 = std::time::Instant::now();
        let report = detect(
            &paths,
            &video,
            duration,
            webcam,
            None,
            &mut Ctx {
                cancel: &cancel,
                progress: &mut |_| {},
                log: &mut |m| println!("log: {m}"),
            },
        )
        .expect("detect");
        let secs = t0.elapsed().as_secs_f64();
        println!("Duración video: {duration:.0} s");
        println!("Intervalo de keyframes: {:.2} s", report.keyframe_interval);
        println!("Tiempo total: {secs:.1} s");
        println!("Zona K/D/A: {:?}", report.kda_rect);
        println!(
            "Partidas: {} (inicios: {:?})",
            report.games,
            report
                .game_starts
                .iter()
                .map(|t| fmt_t(*t))
                .collect::<Vec<_>>()
        );
        println!("Stats: {:?}", report.stats);
        println!("Tramos grises: {}", report.gray_segments.len());
        for (s, e) in &report.gray_segments {
            println!("  gris {} - {}", fmt_t(*s), fmt_t(*e));
        }
        println!("Eventos ({}):", report.events.len());
        for e in &report.events {
            println!(
                "  {} {:?} (inicio {}) K/D/A -> {:?} conf {:.2}",
                fmt_t(e.time_sec),
                e.kind,
                fmt_t(e.start_sec),
                e.kda_after,
                e.confidence
            );
        }
        if let Some(path) = std::env::var_os("SC_LOL_SERIES") {
            let mut out = String::new();
            for (t, s, r) in &report.series {
                out.push_str(&format!("{t:.1}\t{s:.2}\t{r:?}\n"));
            }
            let _ = std::fs::write(path, out);
        }
    }
}
