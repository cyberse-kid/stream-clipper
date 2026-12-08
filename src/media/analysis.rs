//! Análisis de audio en streaming para detectar segmentos candidatos.
//!
//! El audio se lee del stdout de ffmpeg en ventanas de tamaño fijo; nunca se
//! carga completo en memoria.

use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use super::{FfmpegPaths, MediaError, drain_stderr, hidden_command, join_stderr};
use crate::models::{AnalysisParams, CandidateSegment};

/// Piso de nivel en dBFS.
const DB_FLOOR: f32 = -90.0;
/// Por debajo de este nivel una ventana nunca se considera "caliente".
const SILENCE_GUARD_DB: f32 = -50.0;
/// Las ventanas por debajo de este nivel (silencio, pantalla de carga, muerte)
/// no cuentan para el baseline.
const BASELINE_SILENCE_DB: f32 = -60.0;
/// El baseline nunca baja de este piso: salir de un silencio no regala dB.
const BASELINE_FLOOR_DB: f32 = -55.0;
/// Incremento mínimo de progreso entre notificaciones.
const PROGRESS_STEP: f32 = 0.005;

/// RMS de un bloque de muestras en dBFS (piso −90 dB).
fn rms_db(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return DB_FLOOR;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / 32768.0;
    if rms <= 0.0 {
        return DB_FLOOR;
    }
    ((20.0 * rms.log10()) as f32).max(DB_FLOOR)
}

/// Evento: grupo de ventanas calientes.
#[derive(Debug, Clone, PartialEq)]
struct Event {
    start: f64,
    end: f64,
    peak_db: f32,
    peak_time: f64,
    sum_db: f64,
    count: u32,
    baseline_at_peak: f32,
}

/// Información de una ventana procesada (para trazas y diagnóstico).
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
struct WindowTrace {
    t0: f64,
    db: f32,
    baseline: f32,
    hot: bool,
}

/// Detector que recibe valores dB uno a uno (una ventana cada vez).
struct Detector {
    window_sec: f64,
    threshold_db: f32,
    merge_gap_sec: f64,
    baseline_len: usize,
    history: VecDeque<f32>,
    sum: f64,
    active: usize,
    index: u64,
    events: Vec<Event>,
}

impl Detector {
    fn new(params: &AnalysisParams) -> Self {
        let baseline_len = ((params.baseline_sec / params.window_sec).round() as usize).max(1);
        Self {
            window_sec: params.window_sec,
            threshold_db: params.threshold_db,
            merge_gap_sec: params.merge_gap_sec,
            baseline_len,
            history: VecDeque::with_capacity(baseline_len + 1),
            sum: 0.0,
            active: 0,
            index: 0,
            events: Vec::new(),
        }
    }

    fn push(&mut self, db: f32) -> WindowTrace {
        let baseline = if self.history.is_empty() {
            db.max(BASELINE_FLOOR_DB)
        } else if self.active == 0 {
            BASELINE_FLOOR_DB
        } else {
            ((self.sum / self.active as f64) as f32).max(BASELINE_FLOOR_DB)
        };
        let t0 = self.index as f64 * self.window_sec;
        let t1 = t0 + self.window_sec;

        let hot = db > baseline + self.threshold_db && db > SILENCE_GUARD_DB;
        if hot {
            match self.events.last_mut() {
                Some(ev) if t0 - ev.end <= self.merge_gap_sec + 1e-9 => {
                    ev.end = t1;
                    ev.sum_db += f64::from(db);
                    ev.count += 1;
                    if db > ev.peak_db {
                        ev.peak_db = db;
                        ev.peak_time = t0 + self.window_sec / 2.0;
                        ev.baseline_at_peak = baseline;
                    }
                }
                _ => self.events.push(Event {
                    start: t0,
                    end: t1,
                    peak_db: db,
                    peak_time: t0 + self.window_sec / 2.0,
                    sum_db: f64::from(db),
                    count: 1,
                    baseline_at_peak: baseline,
                }),
            }
        }

        self.history.push_back(db);
        if db > BASELINE_SILENCE_DB {
            self.sum += f64::from(db);
            self.active += 1;
        }
        if self.history.len() > self.baseline_len
            && let Some(old) = self.history.pop_front()
            && old > BASELINE_SILENCE_DB
        {
            self.sum -= f64::from(old);
            self.active -= 1;
        }
        self.index += 1;
        WindowTrace {
            t0,
            db,
            baseline,
            hot,
        }
    }

    fn windows(&self) -> u64 {
        self.index
    }

    fn into_events(self) -> Vec<Event> {
        self.events
    }
}

/// Segmento intermedio con las estadísticas acumuladas.
#[derive(Debug, Clone)]
struct Seg {
    start: f64,
    end: f64,
    peak_db: f32,
    peak_time: f64,
    sum_db: f64,
    count: u32,
    hot_sec: f64,
    baseline: f32,
    /// Eventos crudos que componen el segmento.
    bursts: u32,
}

/// Limita `seg` a `max_len` centrándolo en el pico.
fn cap_length(seg: &mut Seg, max_len: f64) {
    if seg.end - seg.start > max_len {
        let lo = seg.start;
        let hi = seg.end - max_len;
        let s = (seg.peak_time - max_len / 2.0).clamp(lo, hi.max(lo));
        seg.start = s;
        seg.end = s + max_len;
    }
}

/// Expande `seg` simétricamente hasta `min_len` dentro de [0, duration].
fn expand_to_min(seg: &mut Seg, min_len: f64, duration: f64) {
    let len = seg.end - seg.start;
    if len >= min_len {
        return;
    }
    let target = min_len.min(duration);
    let mut s = seg.start - (target - len) / 2.0;
    let mut e = s + target;
    if s < 0.0 {
        e -= s;
        s = 0.0;
    }
    if e > duration {
        s -= e - duration;
        e = duration;
    }
    seg.start = s.max(0.0);
    seg.end = e;
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// Convierte eventos en candidatos finales.
fn build_segments(
    events: &[Event],
    duration_sec: f64,
    params: &AnalysisParams,
) -> Vec<CandidateSegment> {
    let mut scored = score_segments(events, duration_sec, params);
    scored.truncate(params.max_candidates);
    scored.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    for (i, c) in scored.iter_mut().enumerate() {
        c.id = (i + 1) as u32;
    }
    scored
}

/// Evento crudo con su ventana ya acolchada (pre/post roll y mínimo).
struct Padded<'a> {
    ev: &'a Event,
    start: f64,
    end: f64,
}

/// Construye el segmento de un bloque de eventos consecutivos: cada estadística
/// (pico, media, baseline, tiempo caliente) sale solo de sus propios eventos.
fn block_seg(block: &[Padded], window_sec: f64) -> Seg {
    let mut seg = Seg {
        start: block[0].start,
        end: block.iter().map(|p| p.end).fold(block[0].end, f64::max),
        peak_db: f32::NEG_INFINITY,
        peak_time: block[0].ev.peak_time,
        sum_db: 0.0,
        count: 0,
        hot_sec: 0.0,
        baseline: block[0].ev.baseline_at_peak,
        bursts: block.len() as u32,
    };
    for p in block {
        if p.ev.peak_db > seg.peak_db {
            seg.peak_db = p.ev.peak_db;
            seg.peak_time = p.ev.peak_time;
            seg.baseline = p.ev.baseline_at_peak;
        }
        seg.sum_db += p.ev.sum_db;
        seg.count += p.ev.count;
        seg.hot_sec += f64::from(p.ev.count) * window_sec;
    }
    seg
}

/// Reparte una cadena de eventos solapados en bloques de como mucho
/// `max_clip_sec` (con padding), de forma voraz y sin perder ningún evento.
/// Un evento que por sí solo supera el máximo se centra en su propio pico.
fn split_chain(chain: &[Padded], params: &AnalysisParams) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chain.len() {
        let mut j = i + 1;
        if chain[i].end - chain[i].start <= params.max_clip_sec {
            while j < chain.len() && chain[j].end - chain[i].start <= params.max_clip_sec {
                j += 1;
            }
        }
        let mut seg = block_seg(&chain[i..j], params.window_sec);
        cap_length(&mut seg, params.max_clip_sec);
        out.push(seg);
        i = j;
    }
    out
}

/// Bonus por ráfagas adicionales dentro del bloque (acción sostenida: varias
/// explosiones seguidas, p. ej. una multikill) y su tope.
const BURST_BONUS: f32 = 1.5;
const BURST_BONUS_MAX: f32 = 4.5;
/// Máximo de segundos calientes que aportan bonus de duración.
const BONUS_HOT_CAP_SEC: f64 = 10.0;

/// Puntúa todos los eventos; los encadenados que superan `max_clip_sec` se
/// dividen en varios candidatos. Devuelve los candidatos por score desc
/// (sin recorte a `max_candidates`, ids a 0).
fn score_segments(
    events: &[Event],
    duration_sec: f64,
    params: &AnalysisParams,
) -> Vec<CandidateSegment> {
    let mut padded: Vec<Padded> = events
        .iter()
        .map(|ev| {
            let mut seg = Seg {
                start: (ev.start - params.pre_roll_sec).max(0.0),
                end: (ev.end + params.post_roll_sec).min(duration_sec),
                peak_db: ev.peak_db,
                peak_time: ev.peak_time,
                sum_db: ev.sum_db,
                count: ev.count,
                hot_sec: 0.0,
                baseline: ev.baseline_at_peak,
                bursts: 1,
            };
            if seg.end < seg.start {
                seg.end = seg.start;
            }
            expand_to_min(&mut seg, params.min_clip_sec, duration_sec);
            Padded {
                ev,
                start: seg.start,
                end: seg.end,
            }
        })
        .collect();
    padded.sort_by(|a, b| a.start.total_cmp(&b.start));

    // Cadenas de eventos cuyas ventanas acolchadas se solapan.
    let mut segs: Vec<Seg> = Vec::new();
    let mut chain_start = 0;
    let mut chain_end = f64::NEG_INFINITY;
    for k in 0..=padded.len() {
        let breaks = k == padded.len() || (k > chain_start && padded[k].start >= chain_end);
        if breaks && k > chain_start {
            segs.extend(split_chain(&padded[chain_start..k], params));
            chain_start = k;
        }
        if k < padded.len() {
            chain_end = if k == chain_start {
                padded[k].end
            } else {
                chain_end.max(padded[k].end)
            };
        }
    }

    let mut scored: Vec<CandidateSegment> = segs
        .into_iter()
        .map(|seg| {
            let mean = (seg.sum_db / f64::from(seg.count.max(1))) as f32;
            let bonus = (seg.hot_sec.min(BONUS_HOT_CAP_SEC) * 0.1) as f32;
            let bursts = (BURST_BONUS * seg.bursts.saturating_sub(1) as f32).min(BURST_BONUS_MAX);
            let score = (seg.peak_db - seg.baseline) + 0.5 * (mean - seg.baseline) + bonus + bursts;
            let start = round1(seg.start);
            let end = round1(seg.end);
            CandidateSegment {
                id: 0,
                start_sec: start,
                end_sec: end,
                duration_sec: round1(end - start),
                peak_db: seg.peak_db,
                mean_db: mean,
                baseline_db: seg.baseline,
                score,
                transcript: None,
                event: None,
            }
        })
        .collect();

    scored.sort_by(|a, b| b.score.total_cmp(&a.score));
    scored
}

/// Lee hasta llenar `buf` o llegar a EOF; devuelve los bytes leídos.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn abort(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `on_progress` recibe una fracción 0.0..=1.0.
pub fn analyze_audio(
    paths: &FfmpegPaths,
    input: &Path,
    duration_sec: f64,
    params: &AnalysisParams,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
) -> Result<Vec<CandidateSegment>, MediaError> {
    let (events, effective_duration) = run_detection(
        paths,
        input,
        duration_sec,
        params,
        cancel,
        on_progress,
        &mut |_| {},
    )?;
    let candidates = build_segments(&events, effective_duration, params);
    on_progress(1.0);
    Ok(candidates)
}

/// Lee el audio, detecta eventos y llama a `on_window` por cada ventana.
/// Devuelve los eventos y la duración efectiva.
fn run_detection(
    paths: &FfmpegPaths,
    input: &Path,
    duration_sec: f64,
    params: &AnalysisParams,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(f32),
    on_window: &mut dyn FnMut(&WindowTrace),
) -> Result<(Vec<Event>, f64), MediaError> {
    if params.window_sec.is_nan() || params.window_sec <= 0.0 || params.sample_rate == 0 {
        return Err(MediaError::InvalidMedia(
            "Parámetros de análisis no válidos (ventana o frecuencia de muestreo).".into(),
        ));
    }
    let window_samples =
        ((params.window_sec * f64::from(params.sample_rate)).round() as usize).max(1);

    let mut child = hidden_command(&paths.ffmpeg)
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(input)
        .args(["-vn", "-sn", "-dn", "-ac", "1", "-ar"])
        .arg(params.sample_rate.to_string())
        .args(["-acodec", "pcm_s16le", "-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| MediaError::Spawn {
            tool: "ffmpeg",
            source,
        })?;

    let stderr_handle = child.stderr.take().map(drain_stderr);
    let Some(mut stdout) = child.stdout.take() else {
        abort(&mut child);
        return Err(MediaError::Io(std::io::Error::other(
            "no se pudo capturar la salida de ffmpeg",
        )));
    };

    let mut detector = Detector::new(params);
    let mut bytes = vec![0u8; window_samples * 2];
    let mut samples = vec![0i16; window_samples];
    let mut last_reported = 0.0f32;

    loop {
        if cancel.load(Ordering::Relaxed) {
            abort(&mut child);
            let _ = join_stderr(stderr_handle);
            return Err(MediaError::Cancelled);
        }
        let n = match read_full(&mut stdout, &mut bytes) {
            Ok(n) => n,
            Err(e) => {
                abort(&mut child);
                let _ = join_stderr(stderr_handle);
                return Err(MediaError::Io(e));
            }
        };
        let count = n / 2;
        if count == 0 {
            break;
        }
        let (pairs, _) = bytes[..count * 2].as_chunks::<2>();
        for (dst, pair) in samples.iter_mut().zip(pairs) {
            *dst = i16::from_le_bytes(*pair);
        }
        let full = count == window_samples;
        // Una cola muy corta es ruido de redondeo: se ignora.
        if full || count * 4 >= window_samples {
            let tr = detector.push(rms_db(&samples[..count]));
            on_window(&tr);
        }
        if duration_sec > 0.0 {
            let frac =
                ((detector.windows() as f64 * params.window_sec / duration_sec) as f32).min(1.0);
            if frac < 1.0 && frac - last_reported >= PROGRESS_STEP {
                last_reported = frac;
                on_progress(frac);
            }
        }
        if !full {
            break;
        }
    }

    drop(stdout);
    let status = child.wait()?;
    let err_tail = join_stderr(stderr_handle);
    if !status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffmpeg",
            code: status.code(),
            stderr: err_tail,
        });
    }
    if detector.windows() == 0 {
        return Err(MediaError::InvalidMedia(
            "El archivo no tiene pista de audio (o está vacía), no se puede analizar.".into(),
        ));
    }

    let processed = detector.windows() as f64 * params.window_sec;
    let effective_duration = if duration_sec > 0.0 {
        duration_sec
    } else {
        processed
    };
    Ok((detector.into_events(), effective_duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> AnalysisParams {
        AnalysisParams {
            window_sec: 1.0,
            sample_rate: 8000,
            baseline_sec: 10.0,
            threshold_db: 6.0,
            merge_gap_sec: 2.0,
            pre_roll_sec: 2.0,
            post_roll_sec: 2.0,
            min_clip_sec: 4.0,
            max_clip_sec: 20.0,
            max_candidates: 30,
        }
    }

    fn detect(dbs: &[f32], p: &AnalysisParams) -> Vec<Event> {
        let mut d = Detector::new(p);
        for &db in dbs {
            d.push(db);
        }
        d.into_events()
    }

    fn base(n: usize, db: f32) -> Vec<f32> {
        vec![db; n]
    }

    #[test]
    fn rms_silence_and_full_scale() {
        assert_eq!(rms_db(&[]), DB_FLOOR);
        assert_eq!(rms_db(&[0; 100]), DB_FLOOR);
        let loud = rms_db(&[i16::MAX, i16::MIN + 1, i16::MAX, i16::MIN + 1]);
        assert!(loud > -0.1 && loud <= 0.0, "{loud}");
        let half = rms_db(&[16384; 10]);
        assert!((half + 6.02).abs() < 0.05, "{half}");
    }

    #[test]
    fn silence_gives_no_events() {
        assert!(detect(&base(100, -90.0), &params()).is_empty());
    }

    #[test]
    fn constant_noise_gives_no_candidates() {
        let p = params();
        let ev = detect(&base(200, -30.0), &p);
        assert!(ev.is_empty());
        assert!(build_segments(&ev, 200.0, &p).is_empty());
    }

    #[test]
    fn silence_guard_blocks_quiet_peaks() {
        let mut v = base(30, -85.0);
        v[20] = -60.0;
        assert!(detect(&v, &params()).is_empty());
    }

    #[test]
    fn isolated_peaks_give_candidates_with_times() {
        let p = params();
        let mut v = base(100, -40.0);
        v[20] = -10.0;
        v[60] = -12.0;
        v[61] = -12.0;
        let ev = detect(&v, &p);
        assert_eq!(ev.len(), 2);
        assert_eq!((ev[0].start, ev[0].end), (20.0, 21.0));
        assert_eq!((ev[1].start, ev[1].end), (60.0, 62.0));
        let c = build_segments(&ev, 100.0, &p);
        assert_eq!(c.len(), 2);
        assert_eq!((c[0].start_sec, c[0].end_sec), (18.0, 23.0));
        assert_eq!((c[1].start_sec, c[1].end_sec), (58.0, 64.0));
        assert_eq!((c[0].id, c[1].id), (1, 2));
        assert_eq!(c[0].duration_sec, 5.0);
        assert!(c[0].score > 20.0);
        assert!((c[0].baseline_db + 40.0).abs() < 0.01);
    }

    #[test]
    fn nearby_events_merge() {
        let p = params();
        let mut v = base(60, -40.0);
        v[20] = -10.0;
        v[22] = -10.0; // hueco de 1 s <= merge_gap
        let ev = detect(&v, &p);
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].start, ev[0].end), (20.0, 23.0));
        assert_eq!(ev[0].count, 2);
        let mut v = base(60, -40.0);
        v[20] = -10.0;
        v[26] = -10.0;
        assert_eq!(detect(&v, &p).len(), 2);
    }

    #[test]
    fn overlapping_segments_merge() {
        let p = params();
        let mut v = base(60, -40.0);
        v[20] = -10.0;
        v[26] = -10.0;
        let ev = detect(&v, &p);
        assert_eq!(build_segments(&ev, 60.0, &p).len(), 2);
        let mut p2 = p.clone();
        p2.post_roll_sec = 4.0;
        p2.pre_roll_sec = 4.0;
        assert_eq!(build_segments(&ev, 60.0, &p2).len(), 1);
    }

    #[test]
    fn min_length_expands_and_clamps_to_bounds() {
        let mut p = params();
        p.pre_roll_sec = 0.0;
        p.post_roll_sec = 0.0;
        p.min_clip_sec = 10.0;
        let mut v = base(60, -40.0);
        v[30] = -10.0;
        let c = build_segments(&detect(&v, &p), 60.0, &p);
        assert_eq!((c[0].start_sec, c[0].end_sec), (25.5, 35.5));
        let mut v = base(60, -40.0);
        v[1] = -10.0;
        let c = build_segments(&detect(&v, &p), 60.0, &p);
        assert_eq!((c[0].start_sec, c[0].end_sec), (0.0, 10.0));
        let mut v = base(60, -40.0);
        v[58] = -10.0;
        let c = build_segments(&detect(&v, &p), 60.0, &p);
        assert_eq!((c[0].start_sec, c[0].end_sec), (50.0, 60.0));
    }

    #[test]
    fn max_length_centers_on_peak() {
        let mut p = params();
        p.max_clip_sec = 10.0;
        p.merge_gap_sec = 100.0;
        let mut v = base(100, -40.0);
        v[20] = -20.0;
        v[50] = -5.0;
        v[70] = -20.0;
        let ev = detect(&v, &p);
        assert_eq!(ev.len(), 1);
        let c = build_segments(&ev, 100.0, &p);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].duration_sec, 10.0);
        assert_eq!((c[0].start_sec, c[0].end_sec), (45.5, 55.5));
    }

    #[test]
    fn long_chain_is_split_without_losing_events() {
        let p = params();
        let mut v = base(100, -40.0);
        for t in (20..=60).step_by(4) {
            v[t] = -10.0;
        }
        v[44] = -2.0; // pico más alto, en mitad de la cadena
        let ev = detect(&v, &p);
        assert!(ev.len() >= 10, "{}", ev.len());
        let c = score_segments(&ev, 100.0, &p);
        assert!(c.len() >= 3, "{c:?}");
        for e in &ev {
            assert!(
                c.iter()
                    .any(|s| s.start_sec <= e.start && s.end_sec >= e.end),
                "evento {e:?} perdido en {c:?}"
            );
        }
        assert!(c.iter().all(|s| s.duration_sec <= p.max_clip_sec + 0.01));
        // El pico global sigue estando en un candidato con su propio pico.
        assert!(c.iter().any(|s| s.peak_db > -3.0));
        // El resto de candidatos conserva su propio pico (no el global).
        assert!(c.iter().filter(|s| s.peak_db < -5.0).count() >= 2);
    }

    #[test]
    fn single_long_event_is_centered_on_its_peak() {
        let mut p = params();
        p.max_clip_sec = 10.0;
        let mut v = base(100, -40.0);
        p.merge_gap_sec = 100.0;
        for t in [20, 40, 50, 59] {
            v[t] = -20.0;
        }
        v[30] = -5.0;
        let ev = detect(&v, &p);
        assert_eq!(ev.len(), 1);
        let c = build_segments(&ev, 100.0, &p);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].duration_sec, 10.0);
        assert_eq!((c[0].start_sec, c[0].end_sec), (25.5, 35.5));
    }

    #[test]
    fn max_candidates_keeps_best_sorted_by_start() {
        let mut p = params();
        p.max_candidates = 2;
        let mut v = base(200, -40.0);
        v[20] = -20.0;
        v[60] = -5.0;
        v[100] = -10.0;
        v[140] = -25.0;
        let c = build_segments(&detect(&v, &p), 200.0, &p);
        assert_eq!(c.len(), 2);
        assert!(c[0].start_sec < c[1].start_sec);
        assert_eq!((c[0].id, c[1].id), (1, 2));
        assert!(c[0].start_sec < 60.0 && c[1].start_sec > 90.0);
    }

    #[test]
    fn silence_does_not_inflate_score() {
        let p = params();
        let mut v = base(40, -80.0);
        v.extend(base(5, -30.0));
        let ev = detect(&v, &p);
        let c = build_segments(&ev, 45.0, &p);
        assert!(!c.is_empty());
        assert!(c[0].baseline_db >= BASELINE_FLOOR_DB, "{:?}", c[0]);
        assert!(c[0].peak_db - c[0].baseline_db <= 25.01, "{:?}", c[0]);
    }

    #[test]
    fn baseline_is_moving() {
        let p = params();
        let mut v = base(30, -40.0);
        v.extend(base(60, -20.0));
        let ev = detect(&v, &p);
        assert_eq!(ev.len(), 1);
        assert!(ev[0].end - ev[0].start < 15.0);
    }

    fn tool_paths() -> Option<FfmpegPaths> {
        crate::media::ffmpeg::resolve(None).ok()
    }

    #[test]
    fn integration_bursts_detected() {
        let Some(paths) = tool_paths() else { return };
        let file = std::env::temp_dir().join(format!("sc_analysis_{}.wav", std::process::id()));
        let status = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=300:duration=40:sample_rate=8000",
            ])
            .args([
                "-af",
                "volume=0.02,volume='if(between(t,15,17)+between(t,30,32),50,1)':eval=frame",
            ])
            .arg(&file)
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            return;
        }
        let p = AnalysisParams {
            pre_roll_sec: 2.0,
            post_roll_sec: 2.0,
            min_clip_sec: 4.0,
            merge_gap_sec: 3.0,
            ..AnalysisParams::default()
        };
        let cancel = AtomicBool::new(false);
        let mut last = 0.0f32;
        let res = analyze_audio(&paths, &file, 40.0, &p, &cancel, &mut |f| last = f);
        let _ = std::fs::remove_file(&file);
        let Ok(c) = res else {
            panic!("analysis failed: {res:?}");
        };
        assert_eq!(last, 1.0);
        assert!(
            c.iter().any(|s| s.start_sec <= 17.0 && s.end_sec >= 15.0),
            "{c:?}"
        );
        assert!(
            c.iter().any(|s| s.start_sec <= 32.0 && s.end_sec >= 30.0),
            "{c:?}"
        );
    }

    fn parse_time(s: &str) -> f64 {
        let parts: Vec<f64> = s
            .split(':')
            .map(|p| p.trim().parse::<f64>().unwrap_or(0.0))
            .collect();
        parts.iter().fold(0.0, |acc, v| acc * 60.0 + v)
    }

    fn mmss(t: f64) -> String {
        let t = t.max(0.0) as u64;
        format!("{}:{:02}", t / 60, t % 60)
    }

    /// Diagnóstico manual: SC_DIAG_INPUT, SC_DIAG_AT (s o mm:ss), SC_DIAG_SPAN (s, def. 90).
    /// `cargo test diagnose_file -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn diagnose_file() {
        let input = std::env::var("SC_DIAG_INPUT").expect("SC_DIAG_INPUT");
        let at = parse_time(&std::env::var("SC_DIAG_AT").expect("SC_DIAG_AT"));
        let span = std::env::var("SC_DIAG_SPAN")
            .ok()
            .map_or(90.0, |v| parse_time(&v));
        let paths = tool_paths().expect("ffmpeg no encontrado");
        let input = Path::new(&input);
        let duration = crate::media::ffmpeg::probe_duration(&paths, input).expect("ffprobe");
        let params = AnalysisParams::default();
        let cancel = AtomicBool::new(false);
        let (lo, hi) = (at - span / 2.0, at + span / 2.0);
        let mut trace: Vec<WindowTrace> = Vec::new();
        let started = std::time::Instant::now();
        let (events, eff) = run_detection(
            &paths,
            input,
            duration,
            &params,
            &cancel,
            &mut |_| {},
            &mut |w| {
                if w.t0 >= lo && w.t0 <= hi {
                    trace.push(*w);
                }
            },
        )
        .expect("análisis");
        let all = score_segments(&events, eff, &params);
        println!("duracion={duration:.1}s analisis={:.1?}", started.elapsed());
        println!(
            "eventos detectados={} candidatos tras fusion (sin limite)={} limite={}",
            events.len(),
            all.len(),
            params.max_candidates
        );
        println!(
            "eventos crudos (antes de pre/post roll, fusion y recorte) que tocan AT+-{span:.0}s:"
        );
        for e in events
            .iter()
            .filter(|e| e.end >= lo - span && e.start <= hi + span)
        {
            println!(
                "  {}-{} ({:.0}s, {} ventanas calientes) peak {:.1} dB en {} base {:.1}",
                mmss(e.start),
                mmss(e.end),
                e.end - e.start,
                e.count,
                e.peak_db,
                mmss(e.peak_time),
                e.baseline_at_peak
            );
        }
        let transcribe_max = crate::models::AppConfig::default().transcribe_max;
        println!("rango id  inicio-fin  score  peak  mean  base  [T=transcrito / C=candidato]");
        for (i, c) in all.iter().enumerate() {
            let mark = if i < transcribe_max {
                "T"
            } else if i < params.max_candidates {
                "C"
            } else {
                "-"
            };
            println!(
                "#{:<3} {} {}-{} {:>6.2} {:>6.1} {:>6.1} {:>6.1} {}",
                i + 1,
                mark,
                mmss(c.start_sec),
                mmss(c.end_sec),
                c.score,
                c.peak_db,
                c.mean_db,
                c.baseline_db,
                if c.start_sec <= at && c.end_sec >= at {
                    "<== cubre AT"
                } else {
                    ""
                }
            );
        }
        match all
            .iter()
            .position(|c| c.start_sec <= at && c.end_sec >= at)
        {
            Some(i) => println!(
                "RESULTADO: AT={} cubierto por candidato rango #{} (transcrito={}, candidato={}); score={:.2}",
                mmss(at),
                i + 1,
                i < transcribe_max,
                i < params.max_candidates,
                all[i].score
            ),
            None => println!("RESULTADO: ningun candidato cubre AT={}", mmss(at)),
        }
        println!("t(s)  mm:ss     dB  base  d-base  hot");
        for w in &trace {
            println!(
                "{:>7.1} {:>5} {:>6.1} {:>6.1} {:>6.1} {}",
                w.t0,
                mmss(w.t0),
                w.db,
                w.baseline,
                w.db - w.baseline,
                if w.hot { "HOT" } else { "" }
            );
        }
    }

    #[test]
    fn integration_cancel() {
        let Some(paths) = tool_paths() else { return };
        let cancel = AtomicBool::new(true);
        let p = AnalysisParams::default();
        let res = analyze_audio(
            &paths,
            Path::new("no_existe.wav"),
            10.0,
            &p,
            &cancel,
            &mut |_| {},
        );
        assert!(matches!(res, Err(MediaError::Cancelled)));
    }
}
