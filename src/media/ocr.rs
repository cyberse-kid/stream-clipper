//! OCR local con `Windows.Media.Ocr` (solo Windows; sin red, sin modelos propios).

/// Palabra reconocida con su caja en píxeles de la imagen de entrada.
#[derive(Debug, Clone)]
pub struct OcrWord {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Línea reconocida: texto completo y sus palabras.
#[derive(Debug, Clone)]
pub struct OcrLine {
    pub text: String,
    pub words: Vec<OcrWord>,
}

#[cfg(windows)]
pub use imp::Ocr;

#[cfg(not(windows))]
pub struct Ocr;

#[cfg(not(windows))]
impl Ocr {
    pub fn new() -> Result<Self, String> {
        Err("El OCR local solo está disponible en Windows.".to_string())
    }

    pub fn recognize_gray(&self, _w: u32, _h: u32, _gray: &[u8]) -> Result<Vec<OcrLine>, String> {
        Err("El OCR local solo está disponible en Windows.".to_string())
    }
}

#[cfg(windows)]
mod imp {
    use super::{OcrLine, OcrWord};
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    pub struct Ocr {
        engine: OcrEngine,
    }

    fn e(err: windows::core::Error) -> String {
        err.to_string()
    }

    impl Ocr {
        /// Crea el motor con es-ES, es-MX o el idioma del perfil del usuario
        /// (los dígitos no dependen del idioma).
        pub fn new() -> Result<Self, String> {
            // S_FALSE / RPC_E_CHANGED_MODE no son fatales: el hilo ya está inicializado.
            // SAFETY: llamada de inicialización de COM sin punteros.
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            for tag in ["es-ES", "es-MX", "en-US"] {
                let engine = Language::CreateLanguage(&HSTRING::from(tag))
                    .and_then(|l| OcrEngine::TryCreateFromLanguage(&l));
                if let Ok(engine) = engine {
                    return Ok(Self { engine });
                }
            }
            OcrEngine::TryCreateFromUserProfileLanguages()
                .map(|engine| Self { engine })
                .map_err(|_| "Windows no tiene ningún idioma de OCR instalado.".to_string())
        }

        /// Reconoce una imagen en escala de grises (1 byte por píxel).
        pub fn recognize_gray(&self, w: u32, h: u32, gray: &[u8]) -> Result<Vec<OcrLine>, String> {
            if gray.len() != (w * h) as usize {
                return Err("Tamaño de imagen inconsistente.".to_string());
            }
            let mut bgra = Vec::with_capacity(gray.len() * 4);
            for &g in gray {
                bgra.extend_from_slice(&[g, g, g, 255]);
            }
            let writer = DataWriter::new().map_err(e)?;
            writer.WriteBytes(&bgra).map_err(e)?;
            let buffer = writer.DetachBuffer().map_err(e)?;
            let bmp = SoftwareBitmap::CreateCopyFromBuffer(
                &buffer,
                BitmapPixelFormat::Bgra8,
                w as i32,
                h as i32,
            )
            .map_err(e)?;
            let result = self
                .engine
                .RecognizeAsync(&bmp)
                .map_err(e)?
                .join()
                .map_err(e)?;
            let mut out = Vec::new();
            for line in result.Lines().map_err(e)? {
                let mut words = Vec::new();
                for word in line.Words().map_err(e)? {
                    let r = word.BoundingRect().map_err(e)?;
                    words.push(OcrWord {
                        text: String::from_utf16_lossy(&word.Text().map_err(e)?),
                        x: r.X,
                        y: r.Y,
                        w: r.Width,
                        h: r.Height,
                    });
                }
                out.push(OcrLine {
                    text: String::from_utf16_lossy(&line.Text().map_err(e)?),
                    words,
                });
            }
            Ok(out)
        }
    }
}
