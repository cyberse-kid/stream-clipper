//! Reproductor ligero para el editor de diseño vertical.
//!
//! Con audio opcional (ver [`super::sound`]); el reloj de audio manda sobre
//! el vídeo. Dos piezas:
//! - [`Player`]: un hilo que lanza ffmpeg desde un instante, lee fotogramas
//!   RGBA de tamaño fijo y los entrega ritmados a tiempo real por un canal
//!   acotado. Nunca guarda más de unos pocos fotogramas en memoria.
//! - [`SeekWorker`]: un hilo que extrae fotogramas sueltos (para el arrastre
//!   de la barra), atendiendo siempre solo la última petición.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::sound::{AudioFeed, AudioHandle};
use super::{FfmpegPaths, MediaError, drain_stderr, hidden_command, join_stderr};

/// Fotogramas por segundo de la reproducción.
pub const PLAY_FPS: f64 = 15.0;
/// Capacidad del canal de fotogramas (RAM acotada: ~2 fotogramas en vuelo).
const CHANNEL_CAP: usize = 2;
/// Un fotograma con más de este retraso (en fotogramas) se descarta.
const LATE_FRAMES: f64 = 2.0;
/// Intervalo mínimo entre extracciones sueltas mientras se arrastra.
pub const SEEK_DEBOUNCE: Duration = Duration::from_millis(120);

/// Aviso a la UI (p. ej. `request_repaint`) cuando llega algo nuevo.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

fn wake(w: &Option<Wake>) {
    if let Some(f) = w {
        f();
    }
}

// ---------------------------------------------------------------------------
// Lógica pura
// ---------------------------------------------------------------------------

/// Qué hacer con el fotograma número `index` según el reloj.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    /// Aún es pronto: esperar este tiempo y mostrarlo.
    Wait(Duration),
    /// Mostrar ya.
    Show,
    /// Va muy retrasado: descartarlo para no acumular retraso.
    Drop,
}

/// Ritmo de la reproducción: el fotograma `index` debe verse en
/// `index / fps` segundos desde que salió el primero.
pub fn pace(elapsed: Duration, index: u64, fps: f64) -> Pace {
    if !(fps.is_finite() && fps > 0.0) {
        return Pace::Show;
    }
    let due = index as f64 / fps;
    let e = elapsed.as_secs_f64();
    if e < due {
        Pace::Wait(Duration::from_secs_f64(due - e))
    } else if e - due > LATE_FRAMES / fps {
        Pace::Drop
    } else {
        Pace::Show
    }
}

/// Instante del VOD del fotograma `index` de una reproducción iniciada en `start`.
pub fn frame_time(start: f64, index: u64, fps: f64) -> f64 {
    start + index as f64 / fps
}

/// `true` si ya puede pedirse otra extracción suelta (debounce).
pub fn debounce_ready(since_last: Option<Duration>, interval: Duration) -> bool {
    since_last.is_none_or(|d| d >= interval)
}

// ---------------------------------------------------------------------------
// Extracción de un fotograma suelto
// ---------------------------------------------------------------------------

/// Modo de extracción de un fotograma suelto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekMode {
    /// Exacto (decodifica desde el keyframe anterior hasta el instante).
    Precise,
    /// Rápido: solo keyframes y sin descartar hasta el instante. Sirve para
    /// ver "por dónde va" al arrastrar.
    Fast,
}

/// Extrae un fotograma RGBA `w`x`h` en `time_sec`.
pub fn extract_frame(
    paths: &FfmpegPaths,
    input: &Path,
    time_sec: f64,
    w: usize,
    h: usize,
    mode: SeekMode,
) -> Result<Vec<u8>, MediaError> {
    let mut cmd = hidden_command(&paths.ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error"]);
    if mode == SeekMode::Fast {
        cmd.args(["-noaccurate_seek", "-skip_frame", "nokey"]);
    }
    let out = cmd
        .arg("-ss")
        .arg(format!("{:.3}", time_sec.max(0.0)))
        .arg("-i")
        .arg(input)
        .args(["-frames:v", "1", "-an", "-sn", "-vf"])
        .arg(format!("scale={w}:{h}:flags=fast_bilinear"))
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .map_err(|source| MediaError::Spawn {
            tool: "ffmpeg",
            source,
        })?;
    if !out.status.success() {
        return Err(MediaError::ProcessFailed {
            tool: "ffmpeg",
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    if out.stdout.len() != w * h * 4 {
        return Err(MediaError::InvalidMedia(
            "No se pudo leer un fotograma en ese instante.".into(),
        ));
    }
    Ok(out.stdout)
}

// ---------------------------------------------------------------------------
// Búsqueda (seek) con debounce
// ---------------------------------------------------------------------------

/// Resultado de una extracción suelta.
pub struct SeekResult {
    pub id: u64,
    pub frame: Result<Vec<u8>, String>,
}

#[derive(Default)]
struct SeekState {
    pending: Option<(u64, f64, SeekMode)>,
    closing: bool,
}

/// Hilo que atiende extracciones sueltas; solo se procesa la última petición.
pub struct SeekWorker {
    shared: Arc<(Mutex<SeekState>, Condvar)>,
    rx: Receiver<SeekResult>,
    handle: Option<JoinHandle<()>>,
}

impl SeekWorker {
    pub fn start(
        paths: FfmpegPaths,
        input: PathBuf,
        w: usize,
        h: usize,
        wake_ui: Option<Wake>,
    ) -> SeekWorker {
        let shared: Arc<(Mutex<SeekState>, Condvar)> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let sh = shared.clone();
        let handle = std::thread::spawn(move || {
            loop {
                let job = {
                    let (lock, cv) = &*sh;
                    let Ok(mut st) = lock.lock() else { return };
                    loop {
                        if st.closing {
                            return;
                        }
                        if let Some(j) = st.pending.take() {
                            break j;
                        }
                        st = match cv.wait(st) {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                    }
                };
                let (id, time, mode) = job;
                let frame =
                    extract_frame(&paths, &input, time, w, h, mode).map_err(|e| e.to_string());
                if tx.send(SeekResult { id, frame }).is_err() {
                    return;
                }
                wake(&wake_ui);
            }
        });
        SeekWorker {
            shared,
            rx,
            handle: Some(handle),
        }
    }

    /// Pide un fotograma; sustituye cualquier petición pendiente.
    pub fn request(&self, id: u64, time: f64, mode: SeekMode) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.pending = Some((id, time, mode));
            cv.notify_one();
        }
    }

    /// Siguiente resultado disponible.
    pub fn try_recv(&self) -> Result<SeekResult, TryRecvError> {
        self.rx.try_recv()
    }
}

impl Drop for SeekWorker {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.closing = true;
            st.pending = None;
            cv.notify_one();
        }
        // El hilo puede estar dentro de un ffmpeg (dura décimas de segundo);
        // no bloqueamos la UI esperándolo.
        drop(self.handle.take());
    }
}

// ---------------------------------------------------------------------------
// Reproducción
// ---------------------------------------------------------------------------

/// Parámetros de una reproducción.
#[derive(Debug, Clone)]
pub struct PlayerSpec {
    pub paths: FfmpegPaths,
    pub input: PathBuf,
    /// Instante de inicio en el VOD (s).
    pub start: f64,
    /// Instante final (s); `None`: hasta el fin del video.
    pub end: Option<f64>,
    pub w: usize,
    pub h: usize,
    /// Salida de audio; `None`: sin sonido.
    pub audio: Option<AudioHandle>,
}

/// Evento del reproductor.
pub enum PlayerEvent {
    Frame {
        time: f64,
        rgba: Vec<u8>,
    },
    /// ffmpeg terminó (fin del rango o del video).
    Ended,
    Failed(String),
}

/// Reproducción en curso. Al soltarla se detiene (mata ffmpeg).
pub struct Player {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Child>>,
    rx: Receiver<PlayerEvent>,
    handle: Option<JoinHandle<()>>,
    audio: Option<AudioFeed>,
}

/// Reloj de la reproducción: el audio manda mientras suene; si no hay audio
/// (o se acaba) se sigue con el reloj de pared desde el último valor.
struct Clock {
    audio: Option<AudioHandle>,
    anchor: Instant,
    anchor_secs: f64,
}

impl Clock {
    fn now(&mut self) -> Duration {
        if let Some(a) = &self.audio {
            let c = a.clock();
            if c.started && !c.drained {
                self.anchor = Instant::now();
                self.anchor_secs = c.secs;
                return Duration::from_secs_f64(c.secs);
            }
        }
        Duration::from_secs_f64(self.anchor_secs) + self.anchor.elapsed()
    }
}

/// Envía un evento sin bloquear indefinidamente. Los fotogramas se descartan
/// si el canal está lleno (la UI va lenta); los eventos finales esperan.
fn send_event(
    tx: &SyncSender<PlayerEvent>,
    stop: &AtomicBool,
    ev: PlayerEvent,
    droppable: bool,
) -> bool {
    let mut ev = ev;
    loop {
        match tx.try_send(ev) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(back)) => {
                if droppable {
                    return true;
                }
                if stop.load(Ordering::Relaxed) {
                    return false;
                }
                ev = back;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Player {
    pub fn start(spec: PlayerSpec, wake_ui: Option<Wake>) -> Result<Player, MediaError> {
        let audio_feed = spec
            .audio
            .as_ref()
            .and_then(|a| AudioFeed::start(a, &spec.paths, &spec.input, spec.start, spec.end));
        let clock_audio = audio_feed.as_ref().and(spec.audio.clone());
        let mut cmd = hidden_command(&spec.paths.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-v", "error"])
            .arg("-ss")
            .arg(format!("{:.3}", spec.start.max(0.0)))
            .arg("-i")
            .arg(&spec.input);
        if let Some(end) = spec.end {
            let dur = (end - spec.start).max(0.05);
            cmd.arg("-t").arg(format!("{dur:.3}"));
        }
        cmd.args(["-an", "-sn", "-vf"])
            .arg(format!(
                "fps={PLAY_FPS},scale={}:{}:flags=fast_bilinear",
                spec.w, spec.h
            ))
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(source) => {
                drop(audio_feed);
                return Err(MediaError::Spawn {
                    tool: "ffmpeg",
                    source,
                });
            }
        };
        let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            drop(audio_feed);
            return Err(MediaError::InvalidMedia(
                "No se pudieron abrir las tuberías de ffmpeg.".into(),
            ));
        };
        let err_handle = drain_stderr(stderr);
        let child = Arc::new(Mutex::new(child));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAP);

        let (child_t, stop_t) = (child.clone(), stop.clone());
        let frame_len = spec.w * spec.h * 4;
        let start = spec.start;
        let handle = std::thread::spawn(move || {
            let mut clock: Option<Clock> = None;
            let mut index: u64 = 0;
            let mut got_any = false;
            let outcome = loop {
                if stop_t.load(Ordering::Relaxed) {
                    break None;
                }
                let mut buf = vec![0u8; frame_len];
                if stdout.read_exact(&mut buf).is_err() {
                    break Some(got_any);
                }
                got_any = true;
                let clock = clock.get_or_insert_with(|| {
                    // Primer fotograma: esperar (acotado) a que suene el audio.
                    if let Some(a) = &clock_audio {
                        a.wait_started(Duration::from_millis(1500), &stop_t);
                    }
                    Clock {
                        audio: clock_audio.clone(),
                        anchor: Instant::now(),
                        anchor_secs: 0.0,
                    }
                });
                match pace(clock.now(), index, PLAY_FPS) {
                    Pace::Drop => {
                        index += 1;
                        continue;
                    }
                    Pace::Wait(d) => {
                        // Dormir en tramos cortos para reaccionar a la parada.
                        // Se recalcula con el reloj (el de audio puede ir distinto).
                        let mut wait = d;
                        while !wait.is_zero() && !stop_t.load(Ordering::Relaxed) {
                            std::thread::sleep(wait.min(Duration::from_millis(10)));
                            wait = match pace(clock.now(), index, PLAY_FPS) {
                                Pace::Wait(d) => d,
                                _ => Duration::ZERO,
                            };
                        }
                    }
                    Pace::Show => {}
                }
                if stop_t.load(Ordering::Relaxed) {
                    break None;
                }
                let time = frame_time(start, index, PLAY_FPS);
                index += 1;
                if !send_event(&tx, &stop_t, PlayerEvent::Frame { time, rgba: buf }, true) {
                    break None;
                }
                wake(&wake_ui);
            };
            if let Ok(mut c) = child_t.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
            let err = join_stderr(Some(err_handle));
            if let Some(got) = outcome {
                let ev = if got || err.is_empty() {
                    PlayerEvent::Ended
                } else {
                    PlayerEvent::Failed(err)
                };
                send_event(&tx, &stop_t, ev, false);
                wake(&wake_ui);
            }
        });
        Ok(Player {
            stop,
            child,
            rx,
            handle: Some(handle),
            audio: audio_feed,
        })
    }

    pub fn try_recv(&self) -> Result<PlayerEvent, TryRecvError> {
        self.rx.try_recv()
    }

    /// Detiene la reproducción: marca, mata ffmpeg y espera al hilo.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
        }
        if let Some(a) = &mut self.audio {
            a.stop();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_waits_shows_and_drops() {
        let ms = Duration::from_millis;
        // Fotograma 0 a t=0: mostrar.
        assert_eq!(pace(ms(0), 0, 15.0), Pace::Show);
        // Fotograma 15 a 15 fps vence a 1 s.
        assert_eq!(pace(ms(400), 15, 15.0), Pace::Wait(ms(600)));
        assert_eq!(pace(ms(1000), 15, 15.0), Pace::Show);
        // Hasta 2 fotogramas de retraso aún se muestra; más, se descarta.
        assert_eq!(pace(ms(1100), 15, 15.0), Pace::Show);
        assert_eq!(pace(ms(1200), 15, 15.0), Pace::Drop);
        // fps inválido: nunca bloquea.
        assert_eq!(pace(ms(0), 5, 0.0), Pace::Show);
        assert_eq!(pace(ms(0), 5, f64::NAN), Pace::Show);
    }

    #[test]
    fn frame_time_advances_by_fps() {
        assert!((frame_time(10.0, 0, 15.0) - 10.0).abs() < 1e-9);
        assert!((frame_time(10.0, 30, 15.0) - 12.0).abs() < 1e-9);
    }

    #[test]
    fn debounce_gates_requests() {
        let i = Duration::from_millis(120);
        assert!(debounce_ready(None, i));
        assert!(!debounce_ready(Some(Duration::from_millis(50)), i));
        assert!(debounce_ready(Some(Duration::from_millis(120)), i));
    }

    fn lavfi_paths() -> Option<FfmpegPaths> {
        crate::media::ffmpeg::resolve(None).ok()
    }

    /// Genera un video de prueba; `None` si no hay ffmpeg.
    fn make_video(paths: &FfmpegPaths, tag: &str) -> Option<PathBuf> {
        let src = std::env::temp_dir().join(format!("sc_player_{tag}_{}.mp4", std::process::id()));
        let ok = hidden_command(&paths.ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=30:duration=6",
            ])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "30"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        ok.then_some(src)
    }

    fn spec(paths: FfmpegPaths, input: PathBuf, start: f64, end: Option<f64>) -> PlayerSpec {
        PlayerSpec {
            paths,
            input,
            start,
            end,
            w: 160,
            h: 90,
            audio: None,
        }
    }

    #[test]
    fn player_plays_range_and_ends() {
        let Some(paths) = lavfi_paths() else { return };
        let Some(src) = make_video(&paths, "play") else {
            return;
        };
        let started = Instant::now();
        let r = Player::start(spec(paths, src.clone(), 1.0, Some(2.0)), None);
        let Ok(player) = r else {
            let _ = std::fs::remove_file(&src);
            panic!("no arrancó el reproductor");
        };
        let mut frames = 0;
        let mut last = 0.0;
        let mut ended = false;
        while started.elapsed() < Duration::from_secs(10) {
            match player.try_recv() {
                Ok(PlayerEvent::Frame { time, rgba }) => {
                    assert_eq!(rgba.len(), 160 * 90 * 4);
                    assert!(time >= last);
                    last = time;
                    frames += 1;
                }
                Ok(PlayerEvent::Ended) => {
                    ended = true;
                    break;
                }
                Ok(PlayerEvent::Failed(e)) => {
                    let _ = std::fs::remove_file(&src);
                    panic!("falló: {e}");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let total = started.elapsed();
        drop(player);
        let _ = std::fs::remove_file(&src);
        assert!(ended, "no terminó");
        // 1 s de rango a 15 fps (con descartes por UI lenta, al menos algunos).
        assert!(frames >= 5, "fotogramas: {frames}");
        // Ritmado a tiempo real: no puede acabar mucho antes de 1 s.
        assert!(
            total >= Duration::from_millis(800),
            "demasiado rápido: {total:?}"
        );
    }

    #[test]
    fn player_stops_quickly_and_seek_worker_returns_latest() {
        let Some(paths) = lavfi_paths() else { return };
        let Some(src) = make_video(&paths, "seek") else {
            return;
        };
        // Parada: arranca, espera un fotograma, detiene.
        if let Ok(mut p) = Player::start(spec(paths.clone(), src.clone(), 0.0, None), None) {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) && p.try_recv().is_err() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let s = Instant::now();
            p.stop();
            assert!(s.elapsed() < Duration::from_secs(2));
        }
        // Seek: la última petición gana y las ids se conservan.
        let w = SeekWorker::start(paths, src.clone(), 160, 90, None);
        w.request(1, 0.5, SeekMode::Fast);
        w.request(2, 3.0, SeekMode::Precise);
        let t = Instant::now();
        let mut last_id = 0;
        while t.elapsed() < Duration::from_secs(10) && last_id < 2 {
            match w.try_recv() {
                Ok(r) => {
                    assert!(r.frame.as_ref().is_ok_and(|f| f.len() == 160 * 90 * 4));
                    last_id = r.id;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        drop(w);
        let _ = std::fs::remove_file(&src);
        assert_eq!(last_id, 2);
    }

    /// Mide latencias y RAM sobre un video real grande. Solo lectura.
    /// `cargo test measure_latency -- --ignored --nocapture`
    /// Ruta por defecto o variable `SC_LATENCY_VIDEO`.
    #[test]
    #[ignore]
    fn measure_latency() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            println!("sin ffmpeg");
            return;
        };
        let video = PathBuf::from(
            std::env::var("SC_LATENCY_VIDEO")
                .unwrap_or_else(|_| r"D:\Descargas 2\diecto.mp4".to_string()),
        );
        if !video.exists() {
            println!("no existe {video:?}");
            return;
        }
        let (w, h) = (960, 540);
        for start in [60.0, 1800.0, 3600.0, 6000.0] {
            for (name, mode) in [("preciso", SeekMode::Precise), ("rapido", SeekMode::Fast)] {
                let t = Instant::now();
                let r = extract_frame(&paths, &video, start, w, h, mode);
                println!(
                    "seek {name} a {start:>6.0}s: {:>5} ms ({})",
                    t.elapsed().as_millis(),
                    if r.is_ok() { "ok" } else { "error" }
                );
            }
        }
        for start in [60.0, 3600.0] {
            let t = Instant::now();
            let Ok(mut p) = Player::start(spec_hd(&paths, &video, start, w, h), None) else {
                println!("no arrancó");
                continue;
            };
            let mut first = None;
            let mut frames = 0u32;
            let mut ram = 0u64;
            let mut ram_ff = 0u64;
            while t.elapsed() < Duration::from_secs(8) {
                match p.try_recv() {
                    Ok(PlayerEvent::Frame { .. }) => {
                        if first.is_none() {
                            first = Some(t.elapsed());
                        }
                        frames += 1;
                        if frames == 60 {
                            ram = working_set_mb(&format!("Id {}", std::process::id()));
                            ram_ff = working_set_mb("Name ffmpeg");
                        }
                    }
                    Ok(_) => break,
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
            p.stop();
            println!(
                "play desde {start:>6.0}s: primer fotograma {:?} ms, {frames} fotogramas en {:.1}s, RAM test ~{ram} MB, ffmpeg ~{ram_ff} MB",
                first.map(|d| d.as_millis()),
                t.elapsed().as_secs_f64()
            );
        }
    }

    /// Mide inicio de audio, desfase tras ~20 s y RAM con audio real.
    /// `cargo test measure_audio -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn measure_audio() {
        let Ok(paths) = crate::media::ffmpeg::resolve(None) else {
            println!("sin ffmpeg");
            return;
        };
        let video = PathBuf::from(
            std::env::var("SC_LATENCY_VIDEO")
                .unwrap_or_else(|_| r"D:\Descargas 2\diecto.mp4".to_string()),
        );
        if !video.exists() {
            println!("no existe {video:?}");
            return;
        }
        let out = match crate::media::sound::AudioOut::open() {
            Ok(o) => o,
            Err(e) => {
                println!("sin audio: {e}");
                return;
            }
        };
        let handle = out.handle();
        let ram0 = working_set_mb(&format!("Id {}", std::process::id()));
        for start in [60.0, 3600.0] {
            let mut spec = spec_hd(&paths, &video, start, 960, 540);
            spec.audio = Some(handle.clone());
            let t = Instant::now();
            let Ok(mut p) = Player::start(spec, None) else {
                println!("no arrancó");
                continue;
            };
            let mut first_frame = None;
            let mut audio_start = None;
            let mut max_skew: f64 = 0.0;
            let mut ram = 0u64;
            let mut ram_ff = 0u64;
            while t.elapsed() < Duration::from_secs(21) {
                if audio_start.is_none() && handle.clock().started {
                    audio_start = Some(t.elapsed());
                }
                match p.try_recv() {
                    Ok(PlayerEvent::Frame { time, .. }) => {
                        if first_frame.is_none() {
                            first_frame = Some(t.elapsed());
                        }
                        let c = handle.clock();
                        if c.started && t.elapsed() > Duration::from_secs(5) {
                            let skew = (time - start) - c.secs;
                            max_skew = max_skew.max(skew.abs());
                            if t.elapsed() > Duration::from_secs(20) {
                                println!("  desfase video-audio a ~20 s: {:.0} ms", skew * 1000.0);
                            }
                        }
                        // (la medición de RAM bloquea ~0,4 s: se hace una sola vez)
                        if ram == 0 && t.elapsed() > Duration::from_secs(10) {
                            ram = working_set_mb(&format!("Id {}", std::process::id()));
                            ram_ff = working_set_mb("Name ffmpeg");
                        }
                    }
                    Ok(_) => break,
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
            p.stop();
            println!(
                "audio+video desde {start:>6.0}s: primer fotograma {:?} ms, audio suena a {:?} ms, desfase max {:.0} ms, RAM test {ram0} -> {ram} MB, ffmpeg ~{ram_ff} MB",
                first_frame.map(|d| d.as_millis()),
                audio_start.map(|d| d.as_millis()),
                max_skew * 1000.0
            );
        }
        drop(out);
    }

    fn spec_hd(paths: &FfmpegPaths, video: &Path, start: f64, w: usize, h: usize) -> PlayerSpec {
        PlayerSpec {
            paths: paths.clone(),
            input: video.to_path_buf(),
            start,
            end: None,
            w,
            h,
            audio: None,
        }
    }

    fn working_set_mb(selector: &str) -> u64 {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "[int]((Get-Process -{selector} | Select-Object -First 1).WorkingSet64/1MB)"
                ),
            ])
            .output();
        out.ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(0)
    }
}
