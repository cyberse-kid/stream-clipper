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
}

impl OutputFormat {
    pub fn label(&self) -> &'static str {
        match self {
            OutputFormat::Original => "Original (16:9)",
            OutputFormat::VerticalCrop => "Vertical 9:16 – recorte al centro",
            OutputFormat::VerticalBlur => "Vertical 9:16 – fondo desenfocado",
        }
    }

    pub fn is_vertical(&self) -> bool {
        matches!(
            self,
            OutputFormat::VerticalCrop | OutputFormat::VerticalBlur
        )
    }
}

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
}

impl ExportOptions {
    /// Si hay que recodificar (formato vertical o petición explícita).
    pub fn needs_reencode(&self) -> bool {
        self.reencode || self.format.is_vertical()
    }
}

/// Fila editable de la UI de revisión.
#[derive(Debug, Clone)]
pub struct ReviewClip {
    pub suggestion: ClipSuggestion,
    pub selected: bool,
}

/// Petición de la fase de análisis (ffmpeg + IA).
#[derive(Debug, Clone)]
pub struct AnalysisRequest {
    pub input: PathBuf,
    pub config: AppConfig,
}

/// Petición de la fase de exportación con los clips ya elegidos.
#[derive(Debug, Clone)]
pub struct ExportRequest {
    pub input: PathBuf,
    pub output_dir: PathBuf,
    pub config: AppConfig,
    pub clips: Vec<ClipSuggestion>,
}
