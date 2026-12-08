//! Utilidades multimedia basadas en ffmpeg.

pub mod analysis;
pub mod audio;
pub mod encode;
pub mod export;
pub mod ffmpeg;
pub mod frame;
pub mod lol;
pub mod ocr;
pub mod player;
pub mod preview;
pub mod sound;
pub mod summary;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use thiserror::Error;

#[derive(Debug, Clone)]
pub struct FfmpegPaths {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// ffplay es opcional: solo se usa para la vista previa.
    pub ffplay: Option<PathBuf>,
}

/// Contexto de una operación larga: cancelación, progreso (0..=1) y registro.
pub struct Ctx<'a> {
    pub cancel: &'a AtomicBool,
    pub progress: &'a mut dyn FnMut(f32),
    pub log: &'a mut dyn FnMut(String),
}

impl Ctx<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("{0}")]
    FfmpegNotFound(String),
    #[error("no se pudo ejecutar {tool}: {source}")]
    Spawn {
        tool: &'static str,
        source: std::io::Error,
    },
    #[error("{tool} terminó con error (código {code:?}): {stderr}")]
    ProcessFailed {
        tool: &'static str,
        code: Option<i32>,
        stderr: String,
    },
    #[error("archivo multimedia no válido: {0}")]
    InvalidMedia(String),
    #[error("error de E/S: {0}")]
    Io(#[from] std::io::Error),
    #[error("operación cancelada")]
    Cancelled,
}

/// Crea un `Command` que no abre ventana de consola en Windows.
pub(crate) fn hidden_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

const STDERR_TAIL: usize = 4096;

/// Drena stderr en un hilo aparte conservando solo los últimos ~4 KB.
pub(crate) fn drain_stderr(mut stderr: ChildStderr) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut tail: Vec<u8> = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > STDERR_TAIL {
                        let excess = tail.len() - STDERR_TAIL;
                        tail.drain(..excess);
                    }
                }
            }
        }
        String::from_utf8_lossy(&tail).trim().to_string()
    })
}

/// Espera al hilo drenador y devuelve la cola de stderr.
pub(crate) fn join_stderr(handle: Option<JoinHandle<String>>) -> String {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
}
