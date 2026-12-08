//! Contratos compartidos entre módulos.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AiProvider {
    #[default]
    Groq,
    OpenAi,
    Custom,
}

impl AiProvider {
    pub fn label(&self) -> &'static str {
        match self {
            AiProvider::Groq => "Groq",
            AiProvider::OpenAi => "OpenAI",
            AiProvider::Custom => "Personalizado",
        }
    }

    pub fn default_base_url(&self) -> &'static str {
        match self {
            AiProvider::Groq => "https://api.groq.com/openai/v1",
            AiProvider::OpenAi => "https://api.openai.com/v1",
            AiProvider::Custom => "",
        }
    }

    pub fn default_model(&self) -> &'static str {
        match self {
            AiProvider::Groq => "openai/gpt-oss-120b",
            AiProvider::OpenAi => "gpt-4o-mini",
            AiProvider::Custom => "",
        }
    }

    pub fn default_transcription_model(&self) -> &'static str {
        match self {
            AiProvider::Groq => "whisper-large-v3-turbo",
            AiProvider::OpenAi => "whisper-1",
            AiProvider::Custom => "",
        }
    }
}

/// Formato de salida de los clips y del video resumen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OutputFormat {
    /// Se conserva la relación de aspecto original.
    #[default]
    Original,
    /// 9:16 recortando al centro.
    VerticalCrop,
    /// 9:16 con el video completo sobre un fondo desenfocado.
    VerticalBlur,
    /// 9:16 con pantalla dividida (como el "Diseño de retrato" de Twitch): una
    /// franja para la webcam y otra para el juego, cada una con su rectángulo
    /// de la fuente (ver `PortraitLayout`).
    VerticalWebcam,
    /// 9:16 con la webcam arriba y el juego completo (16:9) debajo, fondo desenfocado.
    VerticalWebcamFull,
}

impl OutputFormat {
    pub fn label(&self) -> &'static str {
        match self {
            OutputFormat::Original => "Original (16:9)",
            OutputFormat::VerticalCrop => "Vertical 9:16 – recorte al centro",
            OutputFormat::VerticalBlur => "Vertical 9:16 – fondo desenfocado",
            OutputFormat::VerticalWebcam => "Vertical 9:16 – dividido (webcam + juego)",
            OutputFormat::VerticalWebcamFull => "Vertical 9:16 – webcam arriba + juego completo",
        }
    }

    pub fn is_vertical(&self) -> bool {
        matches!(
            self,
            OutputFormat::VerticalCrop
                | OutputFormat::VerticalBlur
                | OutputFormat::VerticalWebcam
                | OutputFormat::VerticalWebcamFull
        )
    }
}

/// Rectángulo normalizado (0..1) respecto al fotograma completo.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl NormRect {
    /// Tamaño mínimo (fracción del fotograma) para considerarlo un rectángulo útil.
    pub const MIN_SIZE: f32 = 0.02;

    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// Recorta el rectángulo al fotograma. `None` si algún valor no es finito
    /// o si el resultado es más pequeño que `MIN_SIZE` en alguna dimensión.
    pub fn clamped(self) -> Option<Self> {
        if ![self.x, self.y, self.w, self.h]
            .iter()
            .all(|v| v.is_finite())
        {
            return None;
        }
        let x0 = self.x.clamp(0.0, 1.0);
        let y0 = self.y.clamp(0.0, 1.0);
        let x1 = (self.x + self.w).clamp(0.0, 1.0);
        let y1 = (self.y + self.h).clamp(0.0, 1.0);
        let r = Self {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        };
        (r.w >= Self::MIN_SIZE && r.h >= Self::MIN_SIZE).then_some(r)
    }
}

/// Diseño de retrato (1080x1920) de pantalla dividida: la webcam ocupa una
/// franja y el juego otra, sin superponerse. Cada franja se alimenta de un
/// rectángulo de la fuente (`NormRect` normalizado 0..1 sobre el fotograma
/// completo) cuya proporción en píxeles coincide con la de su franja.
///
/// Es un valor puro: se guarda tal cual en la configuración (global) o por clip
/// (`ReviewClip::layout`). Llama a [`PortraitLayout::normalized`] con el
/// aspecto real de la fuente antes de renderizar o de editar.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PortraitLayout {
    /// Zona de la webcam en la fuente. `None`: el juego ocupa todo el lienzo.
    pub cam: Option<NormRect>,
    /// Zona del juego en la fuente.
    pub game: NormRect,
    /// Fracción del alto del lienzo para la webcam (`MIN_CAM_FRACTION..=MAX_CAM_FRACTION`).
    pub cam_fraction: f32,
    /// `true`: webcam arriba y juego abajo; `false`: al revés.
    pub cam_on_top: bool,
}

impl Default for PortraitLayout {
    fn default() -> Self {
        Self {
            cam: None,
            game: NormRect::new(0.0, 0.0, 1.0, 1.0),
            cam_fraction: Self::DEFAULT_CAM_FRACTION,
            cam_on_top: true,
        }
    }
}

impl PortraitLayout {
    /// Ancho del lienzo de salida.
    pub const CANVAS_W: u32 = 1080;
    /// Alto del lienzo de salida.
    pub const CANVAS_H: u32 = 1920;
    pub const MIN_CAM_FRACTION: f32 = 0.15;
    pub const MAX_CAM_FRACTION: f32 = 0.5;
    pub const DEFAULT_CAM_FRACTION: f32 = 0.30;

    /// `cam_fraction` acotado a su rango (valor no finito: el predeterminado).
    pub fn clamp_fraction(f: f32) -> f32 {
        if f.is_finite() {
            f.clamp(Self::MIN_CAM_FRACTION, Self::MAX_CAM_FRACTION)
        } else {
            Self::DEFAULT_CAM_FRACTION
        }
    }

    /// Alto en píxeles `(webcam, juego)` de cada franja en el lienzo de 1920.
    /// Ambos son pares y suman 1920. Sin webcam: `(0, 1920)`.
    pub fn slot_sizes(&self) -> (u32, u32) {
        if self.cam.is_none() {
            return (0, Self::CANVAS_H);
        }
        let f = Self::clamp_fraction(self.cam_fraction);
        let cam = ((Self::CANVAS_H as f32 * f / 2.0).round() as u32) * 2;
        (cam, Self::CANVAS_H - cam)
    }

    /// Proporción ancho/alto en píxeles de la franja de la webcam
    /// (`0.0` si no hay webcam).
    pub fn slot_aspect_cam(&self) -> f32 {
        match self.slot_sizes().0 {
            0 => 0.0,
            h => Self::CANVAS_W as f32 / h as f32,
        }
    }

    /// Proporción ancho/alto en píxeles de la franja del juego.
    pub fn slot_aspect_game(&self) -> f32 {
        Self::CANVAS_W as f32 / self.slot_sizes().1.max(1) as f32
    }

    /// Ajusta `rect` para que, en píxeles de una fuente de proporción
    /// `src_aspect` (ancho/alto), tenga la proporción `target_aspect_px`.
    /// Conserva el centro y el mayor tamaño posible que cabe dentro del
    /// rectángulo original (solo se encoge, nunca crece); queda dentro de 0..1.
    /// Un rectángulo inválido (no finito o menor que `NormRect::MIN_SIZE`) se
    /// sustituye por el fotograma completo; si las proporciones no son válidas
    /// se devuelve el rectángulo recortado sin más.
    pub fn fit_rect_to_aspect(rect: NormRect, target_aspect_px: f32, src_aspect: f32) -> NormRect {
        let r = rect
            .clamped()
            .unwrap_or_else(|| NormRect::new(0.0, 0.0, 1.0, 1.0));
        let valid = |v: f32| v.is_finite() && v > 0.0;
        if !valid(target_aspect_px) || !valid(src_aspect) {
            return r;
        }
        // Ancho normalizado por cada unidad de alto normalizado.
        let k = target_aspect_px / src_aspect;
        let (mut w, mut h) = (r.w, r.h);
        if w > h * k {
            w = h * k;
        } else {
            h = w / k;
        }
        let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        NormRect {
            x: (cx - w / 2.0).clamp(0.0, (1.0 - w).max(0.0)),
            y: (cy - h / 2.0).clamp(0.0, (1.0 - h).max(0.0)),
            w,
            h,
        }
    }

    /// Versión coherente del diseño para una fuente de proporción `src_aspect`:
    /// `cam_fraction` acotada y los rectángulos de webcam y juego ajustados a
    /// la proporción de su franja. Una webcam inválida pasa a `None`. Es
    /// idempotente. Llámala tras cualquier cambio de `cam_fraction`.
    pub fn normalized(mut self, src_aspect: f32) -> Self {
        self.cam_fraction = Self::clamp_fraction(self.cam_fraction);
        self.cam = self.cam.and_then(NormRect::clamped);
        if let Some(cam) = self.cam {
            let a = self.slot_aspect_cam();
            self.cam = Some(Self::fit_rect_to_aspect(cam, a, src_aspect));
        }
        let a = self.slot_aspect_game();
        self.game = Self::fit_rect_to_aspect(self.game, a, src_aspect);
        self
    }

    /// Diseño inicial: la webcam dada (ajustada a su franja), el juego
    /// centrado a altura completa con la proporción de su franja,
    /// `cam_fraction` 0,30 y la webcam arriba. Sin webcam el juego ocupa todo
    /// el lienzo. El resultado ya está normalizado.
    pub fn default_for(cam: Option<NormRect>, src_aspect: f32) -> Self {
        Self {
            cam,
            ..Self::default()
        }
        .normalized(src_aspect)
    }
}

/// Reproductor usado por "Vista previa".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PreviewPlayer {
    /// Reproductor predeterminado de Windows (con barra, pausa y avance).
    #[default]
    Windows,
    /// ffplay: rápido pero sin barra de progreso.
    Ffplay,
}

impl PreviewPlayer {
    pub fn label(&self) -> &'static str {
        match self {
            PreviewPlayer::Windows => "Reproductor de Windows (con barra)",
            PreviewPlayer::Ffplay => "ffplay (rápido, sin barra)",
        }
    }
}

/// Máximo de clips que se puede pedir a la IA.
pub const MAX_CLIPS_LIMIT: u32 = 40;

fn default_true() -> bool {
    true
}

fn zero_version() -> u32 {
    0
}

/// Versión actual del esquema de configuración (para migraciones).
pub const CONFIG_VERSION: u32 = 2;

fn default_transcribe_max() -> usize {
    30
}

fn default_transcription_language() -> String {
    "es".to_string()
}

fn default_transcription_model() -> String {
    AiProvider::default()
        .default_transcription_model()
        .to_string()
}

fn default_transcription_keywords() -> String {
    "pentakill, quadrakill, triple kill, double kill, ace, shutdown, barón, dragón, Nashor, clutch, outplay, GG".to_string()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Versión del esquema; 0 si el archivo es anterior a las migraciones.
    #[serde(default = "zero_version")]
    pub config_version: u32,
    pub provider: AiProvider,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub ffmpeg_dir: Option<PathBuf>,
    pub last_input_dir: Option<PathBuf>,
    pub last_output_dir: Option<PathBuf>,
    pub reencode_clips: bool,
    pub max_clips: u32,
    pub analysis: AnalysisParams,
    pub output_format: OutputFormat,
    /// Exportar cada clip como archivo individual.
    #[serde(default = "default_true")]
    pub export_individual: bool,
    /// Crear además un video resumen que une los clips elegidos.
    #[serde(default = "default_true")]
    pub make_summary: bool,
    /// Usar el codificador H.264 por GPU si hay uno que funcione.
    #[serde(default = "default_true")]
    pub use_gpu_encoder: bool,
    /// Transcribir con Whisper el audio de los mejores candidatos.
    #[serde(default = "default_true")]
    pub transcribe: bool,
    #[serde(default = "default_transcription_model")]
    pub transcription_model: String,
    /// Código de idioma (p. ej. "es"); vacío = detección automática.
    #[serde(default = "default_transcription_language")]
    pub transcription_language: String,
    #[serde(default = "default_transcribe_max")]
    pub transcribe_max: usize,
    /// Palabras clave que se pasan como `prompt` para ayudar al reconocimiento.
    #[serde(default = "default_transcription_keywords")]
    pub transcription_keywords: String,
    /// Reproductor de la vista previa de clips.
    #[serde(default)]
    pub preview_player: PreviewPlayer,
    /// Zona de la webcam dentro del fotograma (para el formato con webcam).
    #[serde(default)]
    pub webcam_rect: Option<NormRect>,
    /// Diseño de retrato global (formato `VerticalWebcam`); cada clip puede
    /// sustituirlo con `ReviewClip::layout`. `None`: se deriva de `webcam_rect`.
    #[serde(default)]
    pub portrait_layout: Option<PortraitLayout>,
    /// Tapar la webcam dentro del juego para que la cara no salga dos veces.
    #[serde(default = "default_true")]
    pub hide_webcam_in_gameplay: bool,
    /// Detectar kills y muertes de League of Legends (OCR local del K/D/A).
    #[serde(default = "default_true")]
    pub detect_lol_events: bool,
    /// Zona del K/D/A en el HUD; `None` = localizarla automáticamente.
    #[serde(default)]
    pub lol_kda_rect: Option<NormRect>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let provider = AiProvider::Groq;
        Self {
            config_version: CONFIG_VERSION,
            provider,
            base_url: provider.default_base_url().to_string(),
            model: provider.default_model().to_string(),
            api_key: String::new(),
            ffmpeg_dir: None,
            last_input_dir: None,
            last_output_dir: None,
            reencode_clips: false,
            max_clips: 8,
            analysis: AnalysisParams::default(),
            output_format: OutputFormat::default(),
            export_individual: true,
            make_summary: true,
            use_gpu_encoder: true,
            transcribe: true,
            transcription_model: provider.default_transcription_model().to_string(),
            transcription_language: default_transcription_language(),
            transcribe_max: default_transcribe_max(),
            transcription_keywords: default_transcription_keywords(),
            preview_player: PreviewPlayer::default(),
            webcam_rect: None,
            portrait_layout: None,
            hide_webcam_in_gameplay: true,
            detect_lol_events: true,
            lol_kda_rect: None,
        }
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = if self.api_key.is_empty() {
            "<vacía>"
        } else {
            "***"
        };
        f.debug_struct("AppConfig")
            .field("config_version", &self.config_version)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &key)
            .field("ffmpeg_dir", &self.ffmpeg_dir)
            .field("last_input_dir", &self.last_input_dir)
            .field("last_output_dir", &self.last_output_dir)
            .field("reencode_clips", &self.reencode_clips)
            .field("max_clips", &self.max_clips)
            .field("analysis", &self.analysis)
            .field("output_format", &self.output_format)
            .field("export_individual", &self.export_individual)
            .field("make_summary", &self.make_summary)
            .field("use_gpu_encoder", &self.use_gpu_encoder)
            .field("transcribe", &self.transcribe)
            .field("transcription_model", &self.transcription_model)
            .field("transcription_language", &self.transcription_language)
            .field("transcribe_max", &self.transcribe_max)
            .field("preview_player", &self.preview_player)
            .field("webcam_rect", &self.webcam_rect)
            .field("portrait_layout", &self.portrait_layout)
            .field("hide_webcam_in_gameplay", &self.hide_webcam_in_gameplay)
            .field("detect_lol_events", &self.detect_lol_events)
            .field("lol_kda_rect", &self.lol_kda_rect)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnalysisParams {
    pub window_sec: f64,
    pub sample_rate: u32,
    pub baseline_sec: f64,
    pub threshold_db: f32,
    pub merge_gap_sec: f64,
    pub pre_roll_sec: f64,
    pub post_roll_sec: f64,
    pub min_clip_sec: f64,
    pub max_clip_sec: f64,
    pub max_candidates: usize,
}

impl Default for AnalysisParams {
    fn default() -> Self {
        Self {
            window_sec: 0.5,
            sample_rate: 8000,
            baseline_sec: 60.0,
            threshold_db: 6.0,
            merge_gap_sec: 2.5,
            pre_roll_sec: 5.0,
            post_roll_sec: 6.0,
            min_clip_sec: 15.0,
            max_clip_sec: 60.0,
            max_candidates: 40,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSegment {
    pub id: u32,
    pub start_sec: f64,
    pub end_sec: f64,
    pub duration_sec: f64,
    pub peak_db: f32,
    pub mean_db: f32,
    pub baseline_db: f32,
    pub score: f32,
    /// Lo dicho en el tramo (voz del streamer y del anunciador), si se transcribió.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// Hecho del juego detectado en el tramo (p. ej. "Triple kill (7/2/3)").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
}

/// Tipo de evento de juego detectado (League of Legends).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GameEventKind {
    Kill,
    /// Varias kills seguidas (2 = doble, 3 = triple, 4 = cuádruple, 5 = penta).
    MultiKill(u8),
    Death,
    Assist,
}

impl GameEventKind {
    pub fn label(&self) -> String {
        match self {
            GameEventKind::Kill => "Kill".to_string(),
            GameEventKind::MultiKill(2) => "Doble kill".to_string(),
            GameEventKind::MultiKill(3) => "Triple kill".to_string(),
            GameEventKind::MultiKill(4) => "Cuádruple kill".to_string(),
            GameEventKind::MultiKill(n) if *n >= 5 => "Pentakill".to_string(),
            GameEventKind::MultiKill(n) => format!("Multikill x{n}"),
            GameEventKind::Death => "Muerte".to_string(),
            GameEventKind::Assist => "Asistencia".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct GameEvent {
    /// Instante del evento (en multikills, el de la última kill).
    pub time_sec: f64,
    /// Instante de la primera kill de la racha (= `time_sec` en el resto).
    pub start_sec: f64,
    pub kind: GameEventKind,
    pub kda_after: (u32, u32, u32),
    pub confidence: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipSuggestion {
    pub start_sec: f64,
    pub end_sec: f64,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct ExportedClip {
    pub index: usize,
    pub suggestion: ClipSuggestion,
    pub path: PathBuf,
    pub duration_sec: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stage {
    Idle,
    CheckingFfmpeg,
    Analyzing,
    DetectingEvents,
    Transcribing,
    QueryingAi,
    /// La IA ya propuso clips; la UI espera que el usuario elija y edite.
    AwaitingSelection,
    Exporting,
    BuildingSummary,
    Done,
    Failed,
    Cancelled,
}

impl Stage {
    pub fn label(&self) -> &'static str {
        match self {
            Stage::Idle => "En espera",
            Stage::CheckingFfmpeg => "Comprobando ffmpeg",
            Stage::Analyzing => "Analizando audio",
            Stage::DetectingEvents => "Detectando kills y muertes",
            Stage::Transcribing => "Transcribiendo audio",
            Stage::QueryingAi => "Consultando a la IA",
            Stage::AwaitingSelection => "Elige los clips",
            Stage::Exporting => "Exportando clips",
            Stage::BuildingSummary => "Creando video resumen",
            Stage::Done => "Completado",
            Stage::Failed => "Error",
            Stage::Cancelled => "Cancelado",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProgressEvent {
    StageChanged(Stage),
    Progress {
        fraction: f32,
        message: String,
    },
    VideoDuration(f64),
    CandidatesFound(Vec<CandidateSegment>),
    SuggestionsReceived(Vec<ClipSuggestion>),
    ClipExported(ExportedClip),
    /// Ruta del video resumen ya creado.
    SummaryExported(PathBuf),
    Log(String),
    Finished,
    Failed(String),
    Cancelled,
}

/// Opciones de exportación de un clip.
///
/// Regla: si `format.is_vertical()` se recodifica siempre, sea cual sea `reencode`.
#[derive(Debug, Clone, Copy)]
pub struct ExportOptions {
    pub reencode: bool,
    pub format: OutputFormat,
    /// Permitir el codificador por GPU (si se detecta uno).
    pub use_gpu: bool,
    /// Zona de la webcam (solo para `OutputFormat::VerticalWebcam`).
    pub webcam: Option<NormRect>,
    /// Tapar la webcam dentro del juego (solo para `VerticalWebcam`).
    pub hide_webcam: bool,
    /// Diseño dividido ya resuelto y normalizado (solo para `VerticalWebcam`).
    /// `None`: se deriva de `webcam` con proporción 16:9.
    pub layout: Option<PortraitLayout>,
}

impl ExportOptions {
    /// Si hay que recodificar (formato vertical o petición explícita).
    pub fn needs_reencode(&self) -> bool {
        self.reencode || self.format.is_vertical()
    }

    /// Datos del formato vertical con webcam para el grafo de filtros.
    pub fn vertical(&self) -> crate::media::export::VerticalOpts {
        crate::media::export::VerticalOpts {
            webcam: self.webcam,
            hide_webcam: self.hide_webcam,
            layout: self.layout,
        }
    }
}

/// Fila editable de la UI de revisión.
#[derive(Debug, Clone)]
pub struct ReviewClip {
    pub suggestion: ClipSuggestion,
    pub selected: bool,
    /// Diseño de retrato propio de este clip; `None` = usar el global.
    pub layout: Option<PortraitLayout>,
}

/// Petición de la fase de análisis (ffmpeg + IA).
#[derive(Debug, Clone)]
pub struct AnalysisRequest {
    pub input: PathBuf,
    pub config: AppConfig,
    /// Reutilizar el análisis guardado de este video si es válido.
    pub use_cache: bool,
}

/// Petición de la fase de exportación con los clips ya elegidos.
#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub input: PathBuf,
    pub output_dir: PathBuf,
    pub config: AppConfig,
    pub clips: Vec<ClipSuggestion>,
    /// Diseño por clip (misma longitud que `clips`); `None` = usar el global.
    pub layouts: Vec<Option<PortraitLayout>>,
    /// Se suma al número de clip del nombre de archivo (0 en la exportación normal).
    pub number_offset: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_rect_clamps() {
        let r = NormRect::new(0.725, 0.743, 0.275, 0.257).clamped();
        assert!(r.is_some());
        let r = NormRect::new(-0.2, 0.5, 0.5, 0.9).clamped().unwrap();
        assert_eq!((r.x, r.y), (0.0, 0.5));
        assert!((r.w - 0.3).abs() < 1e-6 && (r.h - 0.5).abs() < 1e-6);
        assert!(NormRect::new(0.5, 0.5, 0.0, 0.2).clamped().is_none());
        assert!(NormRect::new(f32::NAN, 0.0, 0.2, 0.2).clamped().is_none());
        assert!(NormRect::new(1.2, 0.0, 0.2, 0.2).clamped().is_none());
    }

    const A169: f32 = 16.0 / 9.0;

    fn px_aspect(r: NormRect, src: f32) -> f32 {
        r.w * src / r.h
    }

    fn inside(r: NormRect) -> bool {
        r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= 1.0 + 1e-6 && r.y + r.h <= 1.0 + 1e-6
    }

    fn user_cam() -> NormRect {
        NormRect::new(0.728125, 0.7416667, 0.27031255, 0.25833333)
    }

    #[test]
    fn slot_sizes_are_even_and_sum() {
        let mut l = PortraitLayout::default_for(Some(user_cam()), A169);
        assert_eq!(l.slot_sizes(), (576, 1344));
        for f in [
            0.0,
            0.15,
            0.2,
            0.3,
            0.333,
            0.5,
            0.9,
            f32::NAN,
            f32::INFINITY,
        ] {
            l.cam_fraction = f;
            let (c, g) = l.slot_sizes();
            assert_eq!(c % 2, 0, "{f}");
            assert_eq!(g % 2, 0, "{f}");
            assert_eq!(c + g, 1920, "{f}");
            assert!((288..=960).contains(&c), "{f} -> {c}");
        }
        l.cam_fraction = 0.0;
        assert_eq!(l.slot_sizes().0, 288);
        l.cam_fraction = 7.0;
        assert_eq!(l.slot_sizes().0, 960);
        l.cam = None;
        assert_eq!(l.slot_sizes(), (0, 1920));
        assert_eq!(l.slot_aspect_cam(), 0.0);
        assert!((l.slot_aspect_game() - 0.5625).abs() < 1e-6);
    }

    #[test]
    fn slot_aspects() {
        let l = PortraitLayout::default_for(Some(user_cam()), A169);
        assert!((l.slot_aspect_cam() - 1080.0 / 576.0).abs() < 1e-6);
        assert!((l.slot_aspect_game() - 1080.0 / 1344.0).abs() < 1e-6);
    }

    #[test]
    fn fit_keeps_center_and_aspect() {
        let r = NormRect::new(0.2, 0.3, 0.4, 0.4);
        for target in [0.5625_f32, 1.0, 1.875, 3.0] {
            let f = PortraitLayout::fit_rect_to_aspect(r, target, A169);
            assert!((px_aspect(f, A169) - target).abs() < 1e-4, "{target}");
            assert!((f.x + f.w / 2.0 - 0.4).abs() < 1e-5);
            assert!((f.y + f.h / 2.0 - 0.5).abs() < 1e-5);
            assert!(f.w <= r.w + 1e-6 && f.h <= r.h + 1e-6);
            assert!(inside(f));
        }
        // Ya con la proporción pedida: no cambia.
        let ok = NormRect::new(0.1, 0.1, 0.2, 0.2 * A169);
        let f = PortraitLayout::fit_rect_to_aspect(ok, 1.0, A169);
        assert!((f.w - ok.w).abs() < 1e-5 && (f.h - ok.h).abs() < 1e-5);
    }

    #[test]
    fn fit_at_edges_and_degenerate() {
        for r in [
            NormRect::new(0.0, 0.0, 1.0, 1.0),
            NormRect::new(0.0, 0.0, 0.3, 0.3),
            NormRect::new(0.7, 0.7, 0.3, 0.3),
            NormRect::new(0.9, 0.0, 0.1, 1.0),
            NormRect::new(-0.5, -0.5, 3.0, 3.0),
        ] {
            for target in [0.5625_f32, 0.8036, 1.875, 4.0] {
                for src in [A169, 1.0, 21.0 / 9.0, 4.0 / 3.0] {
                    let f = PortraitLayout::fit_rect_to_aspect(r, target, src);
                    assert!(inside(f), "{r:?} {target} {src} -> {f:?}");
                    assert!(
                        (px_aspect(f, src) - target).abs() < 1e-3,
                        "{r:?} {target} {src} -> {f:?}"
                    );
                }
            }
        }
        // Rectángulo inválido: fotograma completo ajustado.
        let f = PortraitLayout::fit_rect_to_aspect(
            NormRect::new(f32::NAN, 0.0, 0.5, 0.5),
            0.5625,
            A169,
        );
        assert!((f.h - 1.0).abs() < 1e-6 && (f.x + f.w / 2.0 - 0.5).abs() < 1e-5);
        // Proporciones inválidas: solo se recorta.
        let r = NormRect::new(0.1, 0.1, 0.5, 0.5);
        assert_eq!(PortraitLayout::fit_rect_to_aspect(r, 0.0, A169), r);
        assert_eq!(PortraitLayout::fit_rect_to_aspect(r, 1.0, f32::NAN), r);
    }

    #[test]
    fn default_layout_for_1080p() {
        let l = PortraitLayout::default_for(Some(user_cam()), A169);
        assert!(l.cam_on_top);
        assert_eq!(l.cam_fraction, 0.30);
        let cam = l.cam.unwrap();
        assert!((px_aspect(cam, A169) - 1.875).abs() < 1e-4);
        assert!(inside(cam));
        // Dentro del rectángulo guardado y centrado en él.
        assert!(cam.x >= 0.728125 - 1e-6 && cam.y >= 0.7416667 - 1e-6);
        let g = l.game;
        assert!((g.h - 1.0).abs() < 1e-6 && g.y.abs() < 1e-6);
        assert!((g.x + g.w / 2.0 - 0.5).abs() < 1e-5);
        assert!((px_aspect(g, A169) - 1080.0 / 1344.0).abs() < 1e-4);
        // Sin webcam: el juego a pantalla completa 9:16.
        let n = PortraitLayout::default_for(None, A169);
        assert_eq!(n.cam, None);
        assert!((px_aspect(n.game, A169) - 0.5625).abs() < 1e-4);
        assert!((n.game.h - 1.0).abs() < 1e-6);
        // Fuente ultra ancha y fuente vertical siguen dentro del lienzo.
        for src in [21.0 / 9.0, 9.0 / 16.0, 1.0] {
            let l = PortraitLayout::default_for(Some(user_cam()), src);
            assert!(inside(l.game) && l.cam.is_some_and(inside), "{src}");
        }
    }

    #[test]
    fn normalized_follows_cam_fraction_and_is_idempotent() {
        let base = PortraitLayout::default_for(Some(user_cam()), A169);
        for f in [0.15_f32, 0.2, 0.3, 0.4, 0.5] {
            let l = PortraitLayout {
                cam_fraction: f,
                ..base
            }
            .normalized(A169);
            let cam = l.cam.unwrap();
            assert!(
                (px_aspect(cam, A169) - l.slot_aspect_cam()).abs() < 1e-3,
                "{f}"
            );
            assert!(
                (px_aspect(l.game, A169) - l.slot_aspect_game()).abs() < 1e-3,
                "{f}"
            );
            assert!(inside(cam) && inside(l.game));
            let again = l.normalized(A169);
            let (a, b) = (again.cam.unwrap(), cam);
            assert!((a.w - b.w).abs() < 1e-5 && (a.h - b.h).abs() < 1e-5, "{f}");
            assert!((again.game.w - l.game.w).abs() < 1e-5, "{f}");
        }
        // Fracción fuera de rango o NaN se acota.
        let l = PortraitLayout {
            cam_fraction: 0.9,
            ..base
        }
        .normalized(A169);
        assert_eq!(l.cam_fraction, 0.5);
        let l = PortraitLayout {
            cam_fraction: f32::NAN,
            ..base
        }
        .normalized(A169);
        assert_eq!(l.cam_fraction, 0.30);
        // Webcam inválida: se descarta.
        let l = PortraitLayout {
            cam: Some(NormRect::new(0.5, 0.5, 0.0, 0.1)),
            ..base
        }
        .normalized(A169);
        assert_eq!(l.cam, None);
        assert_eq!(l.slot_sizes(), (0, 1920));
        // Cambiar el lado de la webcam no afecta a los rectángulos.
        let l = PortraitLayout {
            cam_on_top: false,
            ..base
        };
        assert_eq!(l.normalized(A169), l);
    }

    #[test]
    fn cam_at_frame_corner_stays_inside() {
        for cam in [
            NormRect::new(0.0, 0.0, 0.3, 0.3),
            NormRect::new(0.7, 0.7, 0.3, 0.3),
            NormRect::new(0.0, 0.7, 0.3, 0.3),
        ] {
            let l = PortraitLayout::default_for(Some(cam), A169);
            let c = l.cam.unwrap();
            assert!(inside(c), "{cam:?} -> {c:?}");
            assert!(c.x >= cam.x - 1e-6 && c.x + c.w <= cam.x + cam.w + 1e-6);
        }
    }

    #[test]
    fn layout_serde_roundtrip_and_defaults() {
        let l = PortraitLayout::default_for(Some(user_cam()), A169);
        let cfg = AppConfig {
            portrait_layout: Some(l),
            ..AppConfig::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.portrait_layout, Some(l));
        let none = PortraitLayout::default_for(None, A169);
        let cfg = AppConfig {
            portrait_layout: Some(none),
            ..AppConfig::default()
        };
        let back: AppConfig = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back.portrait_layout, Some(none));
        let cfg: AppConfig = toml::from_str("max_clips = 2").unwrap();
        assert_eq!(cfg.portrait_layout, None);
    }
}
