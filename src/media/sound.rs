//! Salida de audio del reproductor del editor.
//!
//! - [`AudioOut`]: abre el dispositivo por defecto con `cpal` (en un hilo
//!   propio, porque el `Stream` no es `Send`) y expone un [`AudioHandle`].
//! - [`AudioFeed`]: un segundo ffmpeg (`-vn -f f32le`) leído en streaming por
//!   un hilo hacia un búfer circular acotado (~0,8 s) que consume el callback.
//!   Nunca se carga el audio completo.
//! - El callback cuenta las muestras consumidas: ese es el reloj maestro del
//!   vídeo ([`AudioHandle::clock`]).

use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};

use super::{FfmpegPaths, drain_stderr, hidden_command, join_stderr};

/// Volumen (0-100) y silencio globales: persisten mientras viva el proceso.
static VOLUME_PCT: AtomicU32 = AtomicU32::new(80);
static MUTED: AtomicBool = AtomicBool::new(false);

pub fn volume_pct() -> u32 {
    VOLUME_PCT.load(Ordering::Relaxed)
}

pub fn set_volume_pct(v: u32) {
    VOLUME_PCT.store(v.min(100), Ordering::Relaxed);
}

pub fn muted() -> bool {
    MUTED.load(Ordering::Relaxed)
}

pub fn set_muted(m: bool) {
    MUTED.store(m, Ordering::Relaxed);
}

/// Segundos de audio que cabe en el búfer circular.
const RING_SECS: f64 = 0.8;
/// Audio mínimo acumulado antes de empezar a sonar (evita cortes al inicio).
const PREFILL_SECS: f64 = 0.15;

#[derive(Default)]
struct Ring {
    /// Muestras f32 estéreo intercaladas (L, R, L, R...).
    buf: VecDeque<f32>,
}

struct Shared {
    ring: Mutex<Ring>,
    /// Generación de la reproducción vigente (un `begin`/`halt` la cambia).
    generation: AtomicU64,
    /// El callback solo consume mientras esté activo.
    active: AtomicBool,
    /// El búfer alcanzó el prefill (o el fin) y ya suena.
    primed: AtomicBool,
    /// El ffmpeg de audio terminó (no llegará más).
    eof: AtomicBool,
    /// Fin alcanzado y búfer vacío: el reloj de audio ya no avanza.
    drained: AtomicBool,
    /// Fotogramas de audio consumidos desde el último `begin`.
    consumed: AtomicU64,
    rate: u32,
}

/// Referencia barata a la salida de audio.
#[derive(Clone)]
pub struct AudioHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for AudioHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AudioHandle({} Hz)", self.shared.rate)
    }
}

/// Reloj de audio.
#[derive(Debug, Clone, Copy)]
pub struct AudioClock {
    /// Segundos de audio ya reproducidos.
    pub secs: f64,
    /// Ya ha sonado algo.
    pub started: bool,
    /// Se acabó el audio (el reloj ya no avanza).
    pub drained: bool,
}

impl AudioHandle {
    pub fn sample_rate(&self) -> u32 {
        self.shared.rate
    }

    fn ring_cap(&self) -> usize {
        (self.shared.rate as f64 * RING_SECS) as usize * 2
    }

    /// Prepara una reproducción nueva: vacía el búfer y devuelve su generación.
    fn begin(&self) -> u64 {
        let s = &self.shared;
        let g = s.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut r) = s.ring.lock() {
            r.buf.clear();
        }
        s.consumed.store(0, Ordering::SeqCst);
        s.primed.store(false, Ordering::SeqCst);
        s.eof.store(false, Ordering::SeqCst);
        s.drained.store(false, Ordering::SeqCst);
        s.active.store(true, Ordering::SeqCst);
        g
    }

    /// Silencio inmediato e invalida a los alimentadores en curso.
    pub fn halt(&self) {
        let s = &self.shared;
        s.generation.fetch_add(1, Ordering::SeqCst);
        s.active.store(false, Ordering::SeqCst);
        if let Ok(mut r) = s.ring.lock() {
            r.buf.clear();
        }
    }

    pub fn clock(&self) -> AudioClock {
        let s = &self.shared;
        let n = s.consumed.load(Ordering::Relaxed);
        AudioClock {
            secs: n as f64 / s.rate.max(1) as f64,
            started: n > 0,
            drained: s.drained.load(Ordering::Relaxed),
        }
    }

    /// Espera (acotado) a que el audio empiece a sonar, acabe o falle.
    pub fn wait_started(&self, timeout: Duration, cancel: &AtomicBool) {
        let t = Instant::now();
        while t.elapsed() < timeout && !cancel.load(Ordering::Relaxed) {
            let s = &self.shared;
            if s.consumed.load(Ordering::Relaxed) > 0 || s.drained.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    }
}

// ---------------------------------------------------------------------------
// Dispositivo (cpal)
// ---------------------------------------------------------------------------

/// Salida de audio abierta. Al soltarla se cierra el stream.
pub struct AudioOut {
    handle: AudioHandle,
    quit: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOut {
    /// Abre el dispositivo por defecto. `Err` con un texto si no hay salida.
    pub fn open() -> Result<AudioOut, String> {
        let (tx, rx) = mpsc::channel::<Result<AudioHandle, String>>();
        let (quit_tx, quit_rx) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let built = build_stream();
            match built {
                Ok((stream, handle)) => {
                    if tx.send(Ok(handle)).is_ok() {
                        // Mantiene el stream vivo hasta que se cierre la salida.
                        let _ = quit_rx.recv();
                    }
                    drop(stream);
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(handle)) => Ok(AudioOut {
                handle,
                quit: Some(quit_tx),
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("El dispositivo de audio no responde.".into()),
        }
    }

    pub fn handle(&self) -> AudioHandle {
        self.handle.clone()
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.handle.halt();
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn build_stream() -> Result<(cpal::Stream, AudioHandle), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "Sin dispositivo de salida de audio.".to_string())?;
    let config = device
        .default_output_config()
        .map_err(|e| format!("Audio: {e}"))?;
    let rate = config.sample_format();
    let stream_cfg: cpal::StreamConfig = config.into();
    let shared = Arc::new(Shared {
        ring: Mutex::new(Ring::default()),
        generation: AtomicU64::new(0),
        active: AtomicBool::new(false),
        primed: AtomicBool::new(false),
        eof: AtomicBool::new(false),
        drained: AtomicBool::new(false),
        consumed: AtomicU64::new(0),
        rate: stream_cfg.sample_rate,
    });
    let channels = stream_cfg.channels as usize;
    let stream = match rate {
        SampleFormat::F32 => make_stream::<f32>(&device, stream_cfg, &shared, channels),
        SampleFormat::I16 => make_stream::<i16>(&device, stream_cfg, &shared, channels),
        SampleFormat::I32 => make_stream::<i32>(&device, stream_cfg, &shared, channels),
        SampleFormat::U16 => make_stream::<u16>(&device, stream_cfg, &shared, channels),
        other => Err(format!("Formato de audio no soportado: {other}")),
    }?;
    stream.play().map_err(|e| format!("Audio: {e}"))?;
    Ok((stream, AudioHandle { shared }))
}

fn make_stream<T>(
    device: &cpal::Device,
    cfg: cpal::StreamConfig,
    shared: &Arc<Shared>,
    channels: usize,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let sh = shared.clone();
    let prefill = (sh.rate as f64 * PREFILL_SECS) as usize * 2;
    device
        .build_output_stream(
            cfg,
            move |data: &mut [T], _| fill(data, channels, &sh, prefill),
            |_e| {},
            None,
        )
        .map_err(|e| format!("Audio: {e}"))
}

/// Callback de cpal: vuelca el búfer al dispositivo (o silencio).
fn fill<T>(data: &mut [T], channels: usize, sh: &Shared, prefill: usize)
where
    T: SizedSample + FromSample<f32>,
{
    let silence = T::from_sample(0.0f32);
    data.fill(silence);
    if !sh.active.load(Ordering::Relaxed) || channels == 0 {
        return;
    }
    let gain = if MUTED.load(Ordering::Relaxed) {
        0.0
    } else {
        let v = VOLUME_PCT.load(Ordering::Relaxed) as f32 / 100.0;
        v * v // curva cuadrática: más natural que lineal
    };
    let Ok(mut ring) = sh.ring.try_lock() else {
        return;
    };
    let eof = sh.eof.load(Ordering::Relaxed);
    if !sh.primed.load(Ordering::Relaxed) {
        if ring.buf.len() >= prefill || (eof && !ring.buf.is_empty()) {
            sh.primed.store(true, Ordering::Relaxed);
        } else {
            if eof {
                sh.drained.store(true, Ordering::Relaxed);
            }
            return;
        }
    }
    let mut done = 0u64;
    for frame in data.chunks_mut(channels) {
        let (Some(l), Some(r)) = (ring.buf.pop_front(), ring.buf.pop_front()) else {
            if eof {
                sh.drained.store(true, Ordering::Relaxed);
            }
            break;
        };
        let (l, r) = (l * gain, r * gain);
        if channels == 1 {
            frame[0] = T::from_sample((l + r) * 0.5);
        } else {
            frame[0] = T::from_sample(l);
            frame[1] = T::from_sample(r);
        }
        done += 1;
    }
    sh.consumed.fetch_add(done, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Alimentador: ffmpeg de audio -> búfer circular
// ---------------------------------------------------------------------------

/// ffmpeg de audio en marcha. Al soltarlo se detiene (sin procesos huérfanos).
pub struct AudioFeed {
    audio: AudioHandle,
    child: Arc<Mutex<Child>>,
    handle: Option<JoinHandle<()>>,
}

impl AudioFeed {
    /// Arranca el audio en `start` (hasta `end`). `None` si ffmpeg no arranca.
    pub fn start(
        audio: &AudioHandle,
        paths: &FfmpegPaths,
        input: &Path,
        start: f64,
        end: Option<f64>,
    ) -> Option<AudioFeed> {
        let mut cmd = hidden_command(&paths.ffmpeg);
        cmd.args(["-hide_banner", "-nostdin", "-v", "error"])
            .arg("-ss")
            .arg(format!("{:.3}", start.max(0.0)))
            .arg("-i")
            .arg(input);
        if let Some(end) = end {
            cmd.arg("-t").arg(format!("{:.3}", (end - start).max(0.05)));
        }
        cmd.args(["-vn", "-sn", "-ac", "2", "-ar"])
            .arg(audio.sample_rate().to_string())
            .args(["-f", "f32le", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let gen_id = audio.begin();
        let mut child = cmd.spawn().ok()?;
        let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            audio.halt();
            return None;
        };
        let err = drain_stderr(stderr);
        let child = Arc::new(Mutex::new(child));
        let (child_t, a) = (child.clone(), audio.clone());
        let cap = audio.ring_cap();
        let handle = std::thread::spawn(move || {
            let sh = &a.shared;
            let mut raw = vec![0u8; 16 * 1024];
            let mut carry = 0usize; // bytes sobrantes al inicio de `raw`
            let mut pending: Vec<f32> = Vec::with_capacity(raw.len() / 4);
            'read: loop {
                let n = match stdout.read(&mut raw[carry..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let total = carry + n;
                let whole = total - total % 8; // fotogramas estéreo f32 completos
                pending.clear();
                pending.extend(
                    raw[..whole]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|b| f32::from_le_bytes(*b)),
                );
                raw.copy_within(whole..total, 0);
                carry = total - whole;
                let mut off = 0;
                while off < pending.len() {
                    if sh.generation.load(Ordering::SeqCst) != gen_id {
                        break 'read;
                    }
                    let pushed = match sh.ring.lock() {
                        Ok(mut r) => {
                            if sh.generation.load(Ordering::SeqCst) != gen_id {
                                break 'read;
                            }
                            let space = cap.saturating_sub(r.buf.len()) & !1;
                            let k = space.min(pending.len() - off);
                            r.buf.extend(&pending[off..off + k]);
                            k
                        }
                        Err(_) => break 'read,
                    };
                    off += pushed;
                    if pushed == 0 {
                        std::thread::sleep(Duration::from_millis(8));
                    }
                }
            }
            if sh.generation.load(Ordering::SeqCst) == gen_id {
                sh.eof.store(true, Ordering::SeqCst);
            }
            if let Ok(mut c) = child_t.lock() {
                let _ = c.kill();
                let _ = c.wait();
            }
            let _ = join_stderr(Some(err));
        });
        Some(AudioFeed {
            audio: audio.clone(),
            child,
            handle: Some(handle),
        })
    }

    /// Silencia, mata ffmpeg y espera al hilo.
    pub fn stop(&mut self) {
        self.audio.halt();
        if let Ok(mut c) = self.child.lock() {
            let _ = c.kill();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioFeed {
    fn drop(&mut self) {
        self.stop();
    }
}
